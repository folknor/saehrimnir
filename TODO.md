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

- **A copied message's multipart boundary follows its new id.** The
  IMAP renderer (`src/imap.rs::multipart_boundary`) and the Gmail one
  (`src/gmail/mail.rs`) both derive the boundary from `Email.id`, so an
  IMAP cross-owner COPY / MOVE (which mints a new id) re-renders a
  structured-attachment message with a different boundary token and
  so different `BODY[]` bytes and size. A content-stable boundary seed
  on `Email`, read by both renderers, would make the copy byte-equal.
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

- **[perf] `CalendarEvent/changes` re-walks the change_log per
  calendar.** `src/jmap_calendar.rs:279-304`. O(C*T) where
  C = calendar count and T ≤ 256. Fixtures have ≤ ~10 calendars
  today; ~2,560 string compares per request is fine. Worth a
  `delta_since_any` helper if a fixture grows >50 calendars.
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
- **[arch] JSCalendar participant id scheme is positional
  (`org`, `att1`, `att2`, ...).** `src/jmap_calendar.rs:225`.
  Removing one attendee from a fixture renumbers everyone after
  it. JSCalendar permits arbitrary participant ids; key on a
  stable hash of email instead. Same shape as the `loc1`
  hardcode for locations (latent because we only ever emit one).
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
- **[gaps] People writes refuse what the fixture `Contact` cannot
  hold.** `createContact` / `updateContact` answer 400 for an email
  label (`type`), a `sourcePrimary` preference, postal addresses and
  a second organization, and `updateContactPhoto` /
  `deleteContactPhoto` are refused outright. So an ordinary bifrost
  create carrying a labelled email, or any photo upload, cannot be
  exercised against the mock. The fix is model growth, not a People
  side table that would shadow the shared email and phone lists:
  `ContactEmail` gains a label, `ContactEmail` / `ContactPhone` a
  preference flag, `Contact` addresses, a list of organizations and a
  photo (bytes plus a served URL). `Fixture` and `Contact` are built by
  exhaustive struct literals in `src/jmap.rs`, `src/imap.rs`,
  `src/jmap_contacts.rs`, `src/graph/contacts.rs` and `src/carddav/`,
  so the change spans every contact projection; each one then decides
  whether to project the new fields. See
  `reference/ratatoskr-people-surface.md` § "Writes: store or refuse"
  and § "Photos".
- **[gaps] No fixture spelling for a permitted but empty directory.**
  An account with zero `[[directory_person]]` rows answers
  `listDirectoryPeople` / `searchDirectoryPeople` with 403, which
  current bifrost reports as a terminal authorization refusal, so a
  corporate account whose GAL is simply empty cannot be staged.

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

- **[security] Listener 401s do not classify the bearer failure.**
  `GET /oauth/userinfo` answers per RFC 6750 section 3: no
  credentials -> 401 bare `WWW-Authenticate: Bearer`, malformed
  Bearer header -> 400 `Bearer error="invalid_request"`, rejected
  token -> 401 `Bearer error="invalid_token"`. The bearer-enforced
  listeners do not: JMAP (`routes::enforce_bearer`), CalDAV,
  CardDAV and EWS send the same bare `Bearer` challenge for a
  missing and a rejected credential, and Graph, Gmail, gcal and
  People send no challenge at all. Fix: let `oauth::check_bearer`
  return the failure class (absent / malformed / invalid) and have
  each listener keep its own body envelope while emitting
  userinfo's challenge for the class. The CalDAV and EWS tests that
  pin `Some("Bearer")` on a credential-free request stay correct;
  the EWS invalid-token case leaves its challenge untested.
- **[test] `GET /test/requests` hides eviction.** The ring drops
  its oldest rows past `REQUEST_LOG_CAP` with nothing in the
  readout saying so, so a whole-run assertion can read an
  incomplete tail as proof a call never happened. Expose a
  dropped-row count alongside the rows (`src/test_admin.rs`
  readout). The count must be captured under the same lock as the
  rows it describes and reset by `clear`, or a concurrent append
  mislabels the snapshot.
- **[housekeeping] `TokenStore::mint` carries an ignored third
  argument** (`_legacy_seed`, the body fingerprint tokens no longer
  carry). Drop it once the test call sites in `tests/api.rs`,
  `tests/gmail.rs`, `tests/gcal.rs`, `tests/people.rs`,
  `tests/smtp.rs`, `tests/imap.rs`, `tests/ews.rs`,
  `tests/caldav.rs` and `tests/change_routing.rs` stop passing it.
- **[docs] `src/shared.rs` names `POST /test/set-latency`;** the
  route is `POST /test/latency`.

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
- `body_html` parallel to `body_text`. Reserved in
  `reference/fixture-format.md`; not implemented. Needs a second
  `Body` variant (or an HTML slot) that the IMAP, Gmail and Graph
  projections render; the same model is what an `Email/set` create's
  text/html leaf needs to be stored (see notes/gaps.md, "`Email/set`
  create drops the HTML body part").
- Multipart MIME via `body_path` for fixtures that want to round-trip
  a real `.eml` rather than authoring per-protocol projections from
  the canonical fields. Attachments are already wired via
  `[[email.attachment]]`; this item is specifically about replacing
  the canonical body+attachments shape with a parsed `.eml`.
- Larger named fixtures beyond `fixtures/jmap-bulk.lua`. The
  `bulk_emails` / `bulk_threads` / `bulk_mailboxes` builders make
  medium (~1k), huge-thread, and many-folders fixtures one-liners.
  Author them as M9 sync benchmarks need them.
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
- Gmail push and history fidelity against the shared change log. A
  change step publishes a Pub/Sub notification for every touched
  account even when the transition carries no mail change (published
  from `src/test_admin.rs`), so the follow-up `history.list` returns
  no records; non-mail transitions also fill the history ring, so they
  can evict a Gmail cursor that saw no mail change. And every message
  body is stamped with the account head `historyId`, which bifrost
  reads as the message `ServerVersion`, so an edit to one message
  moves every message's version.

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

- **Graph and Google event writes drop the zone they were written
  in.** `parse_graph_datetime` / gcal `parse_date_time` resolve an
  offsetless `dateTime` through its `timeZone` to a real instant, but
  the stored `Event.time_zone` stays `None` (the fixture model keeps
  Graph / Google on UTC, `reference/fixture-format.md` `[[event]]
  time_zone`). For a single event that is exact. For a RECURRING one
  it is not: the series is anchored to a fixed UTC time, so across a
  DST change its occurrences drift an hour off the wall time the
  client wrote, where the real servers expand in the named zone.
  Closing it means storing the zone on those writes and teaching the
  Graph / gcal read projections (which emit UTC today) and the
  recurrence expander about it.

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
