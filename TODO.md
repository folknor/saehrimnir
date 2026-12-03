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

The A5 / B8 report is now cleared. EWS residue, both parts bifrost
drives that the mock does not serve:

- Autodiscover redirect answers. bifrost follows SOAP
  `RedirectAddress` / `RedirectUrl` and POX `redirectAddr` /
  `redirectUrl` with loop detection and a five-hop cap
  (`crates/graph/src/autodiscover.rs`); the mock only ever answers with
  settings. Needs a fixture switch that stages a redirect chain.
- `MoveItem` between a public folder and a mailbox folder (either
  direction). bifrost translates the mailbox side through Graph
  `translateExchangeIds` (`account/public_write.rs`); the mock answers
  `ErrorFolderNotFound` for a non-public destination. Needs a Graph
  `translateExchangeIds` route (src/graph/) plus a hand-off between
  `public_items` and the mailbox store.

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

Defects surfaced while landing earlier slices, none in their scope:

- **IMAP `APPEND` cannot file a non-UTF-8 or large message.** The
  command reader refuses a non-UTF-8 literal and caps a command at
  `MAX_COMMAND_OCTETS`, and raw message slots are `String`. bifrost's
  rendered drafts and sends fit, but its `send_raw_message` files
  caller bytes into Sent verbatim, and a message with sizeable
  attachments passes the cap. Needs byte-safe framing, raw storage and
  `BODY[]` emission, and a cap sized for mail (or `APPENDLIMIT`).

## From the 2026-05-10 multi-agent review (today's slice)

Findings from a four-agent (bugs / security / perf / arch) sweep of
the four commits in today's slice (`2aff7e6..bb2ecef`: JMAP
calendar, cross-protocol raw_bytes + slow-paging, People API,
Google Calendar). Only items that need work end up here.

### Eventually (only when something forces it)

- **[bugs] gcal POST/PATCH/DELETE/move accept mutations regardless
  of `accessRole`.** `src/gcal/events.rs` (`create_event`,
  `patch_event`, `delete_event`, `move_event`). Hidden today because
  `serialize_calendar` hardcodes `accessRole: "owner"` on every
  calendar. bifrost derives `can_create_events` / `can_update_events`
  / `can_delete_events` from that role (owner and writer write), so
  the role is capability-bearing. Pair the gate with the schema change
  below: a mutation on a `reader` / `freeBusyReader` calendar is 403,
  and `move` needs write on both ends. Adding the field to
  `fixture::Calendar` also touches the struct literal in the CalDAV
  `MKCALENDAR` handler (`src/caldav/mod.rs`).
- **[bugs] gcal PATCH ignores `If-Match`.** bifrost sends one on
  event updates, but `patch_event` neither checks it nor serves an
  ETag that moves with the event (it derives from the event id), so a
  stale-version write is never refused with 412.
- **[gaps] Graph serves and stores no contact photo.** The fixture
  `Contact` holds one (People, JMAP and CardDAV read and write it), but
  bifrost's Graph photo upload (`PUT .../contacts/{id}/photo/$value`
  in `crates/graph/src/account/contacts.rs`) and photo read have no
  route; they belong in the `src/graph/contacts.rs` router.
- **[gaps] CardDAV PUT silently drops vCard properties the model has
  no slot for** (`BDAY`, `URL`, `NICKNAME`, Apple `itemN.X-ABLabel`,
  ...), against the store-or-refuse rule every other contact writer
  follows. An Apple-style `item1.EMAIL` + `item1.X-ABLabel:Work` loses
  its label. Refusing them outright would 400 ordinary third-party
  cards, so the choice (refuse, store, or map `X-ABLabel` onto the
  label) needs a ruling.
- **[gaps] People `createContact` still ignores output-only Person
  fields that carry values** (`coverPhotos` and kin). `photos` is
  refused; the rest are accepted and dropped.
- **[bugs] CalDAV / CardDAV PUT return an ETag for a body the mock
  re-serialized.** Both parse the request and store the canonical
  record, so the GET bytes can differ from the PUT bytes, yet the
  response carries the new strong ETag (RFC 4791 section 5.3.4 and
  RFC 6352 section 6.3.2.3: a server that does not store the body
  octet for octet must not return one). Omit it when the served bytes
  differ from the received ones.
- **[bugs] Graph contact list `$filter` reads any quoted filter as an
  email filter** (`parse_contact_email_filter` in
  `src/graph/contacts.rs`), so a different quoted filter shape is
  answered as an email match instead of falling through or refusing.
- **[housekeeping] Stale People module docs.** `src/people/mod.rs`
  still says the photo verbs are refused and that an account with no
  directory people answers 403; the photo verbs now store and clear,
  and directory access is `[[account]] directory` (see
  `reference/ratatoskr-people-surface.md`).
- **[housekeeping] Standard base64 is hand-rolled four times**
  (`src/push.rs`, `src/graph/mail.rs`, `src/ews/xml.rs`, and the
  decoder `fixture::base64_decode_standard`). One module would do.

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

## Fixture format growth

Remaining items are unblocked-but-unneeded.

- Raw deliveries (`Email::from_raw_rfc822`: `POST /test/email`, JMAP
  `Email/import`, Gmail `messages.send`, Graph raw-MIME create) keep
  `attachments` empty. A multipart message's parts are therefore
  invisible to JMAP `attachments` / `hasAttachment`, Graph
  `hasAttachments` and attachment downloads, and IMAP `BODY[N]` for
  N > 1 (NIL). Projecting the parts into `Attachment` rows in
  `from_raw_rfc822` alone is NOT the fix: the IMAP (`BODYSTRUCTURE`,
  `BODY[N]`) and Gmail (payload) raw paths serve `raw_bytes` as one
  text leaf and ignore `attachments`, so JMAP and Graph would report
  parts those two deny. It needs those raw paths to project the same
  part list, in the same change.
- Multipart MIME via `body_path` for fixtures that want to round-trip
  a real `.eml` rather than authoring per-protocol projections from
  the canonical fields. Attachments are already wired via
  `[[email.attachment]]`; this item is specifically about replacing
  the canonical body+attachments shape with a parsed `.eml`. It rides
  the same parse as the raw-delivery entry above: a raw message's
  parts projected into the shared MIME tree (`src/mime.rs`), which
  IMAP and Gmail already walk for structured mail, and into the
  `Body` / `attachments` slots JMAP and Graph read.
- Per-calendar `accessRole` so gcal can refuse mutations on
  read-only calendars (today every calendar serializes as
  `owner`). Lands with the gcal `accessRole` gate above, in both
  loaders and `reference/fixture-format.md`.

## Microsoft Graph (other future work)

v0 mail, calendar, contacts, categories, and `/v1.0/users/{id}/...`
per-account routing across all four resource families are complete.
Group enumeration is tracked under "Priority" above. Remaining
future Graph work:

- OneDrive attachment hosting. bifrost drives it today, not someday:
  an over-limit attachment goes through `host_attachment`
  (`crates/graph/src/account/cloud.rs`), which POSTs
  `{prefix}/drive/root:/Attachments/{name}:/createUploadSession`,
  PUTs the bytes in ranges to the returned `uploadUrl`, then POSTs
  `/drive/items/{id}/createLink`. The mock serves none of it (Graph
  catchall 404). Lives in src/graph/.

EWS SOAP + Autodiscover (public folders, the public-mail write set,
EWS-streaming push) is landed as its own listener (`src/ews/`); see
the Priority section for the remaining EWS residue.

## Gmail (future work)

v0 mail-sync surface is complete. SendAs / signatures
bidirectional sync (list + per-address GET + PATCH on
`/gmail/v1/users/me/settings/sendAs`) is landed with the
`[[send_as]]` fixture table. Remaining future Gmail work:

- Google Drive resumable uploads. bifrost drives them
  (`crates/google/src/drive/api.rs`: `POST
  {drive_base}/upload/drive/v3/files?uploadType=resumable`, the session
  `Location` it must admit under the same upload subtree, then
  `drive/v3/files/{id}/permissions` and `?fields=webViewLink`) from its
  cloud-attachment path. A separate Google host, so a listener of its
  own with a configurable drive base on the bifrost side.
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
free-busy, a PUT body's VALARMs and TZID (reads serve fixture
reminders and zones; a PUT drops both), structured attachments,
per-event VTIMEZONE blocks, and calendar-query `param-filter` /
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
written zone every projection anchors to (Graph, Google and JMAP
writes store it). What is left:

- **No occurrence expansion.** bifrost asks Google for
  `singleEvents=true&showDeleted=true` and reads `originalStartTime`
  per instance; the mock deserializes `singleEvents` and ignores it,
  serving masters. Graph `calendarView` admits a master through the
  coarse `recurrence::event_matches_range` heuristic. So a range read
  across DST cannot show a series keeping its wall clock: that needs
  expansion in the anchor zone with stable occurrence ids, occurrence
  overlap and ordering, and EXDATE / cancelled-instance handling.
- **CalDAV PUT drops the zone.** The PUT handler in
  `src/caldav/mod.rs` builds the event with `time_zone: None` and
  `ical::parse_vevent` reads `DTSTART;TZID=...` digits as UTC, so a
  GET -> summary edit -> PUT round trip of a zoned event moves its
  instant by the zone offset and loses the anchor.
- **EXDATE value kinds.** gcal `parse_gcal_recurrence` only enters
  the exclusion branch for a literal `EXDATE:` prefix, so the
  `EXDATE;TZID=...:` form its comment claims to strip never reaches
  it, and DATE values do not parse. CalDAV drops EXDATE parameters
  and emits every exclusion in UTC. JMAP emits no exclusions though
  bifrost reads `recurrenceOverrides` / `excludedDates`.
- **UNTIL value kinds.** `recurrence::ParsedRule` collapses DATE,
  floating and UTC `UNTIL` into one timestamp. Graph `endDate` is
  written as `T235959Z` and read back as the UTC date; JMAP reads a
  LocalDateTime `until` as UTC and emits UTC digits as a
  LocalDateTime. For a zoned series each can move the last
  occurrence by a day.
- **JMAP `duration` is elapsed time.** A duration spanning a DST
  change is emitted as elapsed hours; bifrost adds it to the local
  start, so its local end is an hour off. RFC 8984 durations of whole
  days are nominal (civil) days.
- **Graph `relativeYearly` is not parsed** by
  `parse_graph_recurrence`, which bifrost can write; the series is
  dropped.
- **Graph and gcal timed output drops fractional seconds**
  (`format!("{:.0}")`) that the write paths accept and store.
- **`Event::real_span` is now the identity.** Its one remaining
  caller is the CalDAV time-range REPORT in `src/caldav/mod.rs`;
  inline `start` / `end` there and delete it.
- **JMAP RSVP cannot find its participant.** bifrost's RSVP first
  calls `ParticipantIdentity/get` (JMAP Calendars draft) for the
  account's scheduling addresses and then matches participants'
  `calendarAddress` against them. The participant projection now
  emits `calendarAddress`, but `ParticipantIdentity/get` is not
  dispatched (`src/jmap.rs` method table), so the RSVP still fails
  with no identity to answer as.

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
