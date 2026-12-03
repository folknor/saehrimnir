# TODO

Running task list, ordered by what ratatoskr is actively waiting on.
Per-protocol design notes live alongside in `reference/`; this file just
tracks what's next. See [Status](AGENTS.md#status) in `AGENTS.md` for landed work.

## Priority (no particular order)

Concrete next-up items lifted above the per-protocol backlogs.

From the ratatoskr A5 / B8-groups gap report:

- **[done] B8-groups OData type-cast twins.** `/groups/{id}/
  transitiveMembers[/microsoft.graph.user]` and
  `/me`- / `/users/{id}`-`/memberOf/microsoft.graph.group`. See the
  Graph notes under [Status](AGENTS.md#status).
- **[done] Graph shared-mailbox `/users/{id}` per-message twins.**
  Already implemented; pinned with tests (single-message GET,
  `$value`, `$batch` sub-requests, calendarView).
- **[done] IMAP NAMESPACE + MYRIGHTS/GETACL + `#user/` shared
  folders.** Fixture `[[acl]]` grants + other-users namespace read
  path. See the IMAP notes under [Status](AGENTS.md#status) and
  `reference/ratatoskr-imap-surface.md`.
- **[done] EWS SOAP + Autodiscover (A5b).** Dedicated listener
  (`src/ews/`, `--ews-port`): Autodiscover GetUserSettings,
  FindFolder / FindItem / GetItem over `[[public_folder]]` /
  `[[public_item]]`, and Subscribe / GetStreamingEvents /
  Unsubscribe streaming push wired through `PushHub`. See the EWS
  notes under [Status](AGENTS.md#status) and
  `reference/ratatoskr-ews-surface.md`. Follow-ups below.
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

## Gmail list `includeSpamTrash`

- [ ] The Gmail list routes validate `includeSpamTrash` but list Spam
  and Trash whatever its value. Real Gmail leaves them out when it is
  absent or `false`, unless the query names them (`in:spam`,
  `in:trash`, `in:anywhere`). bifrost always sends `true`, so no
  consumer path differs today; honouring it moves the base set every
  sync-path list reads, so it needs its own pass over the tests that
  list without the parameter.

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

- **[gaps] The Lua loader builds no calendars.** `src/lua.rs` sets
  `calendars: vec![]` and has no `calendar` builder, so calendars, and
  with them roles and calendar zones, are TOML-only.

## Auth and request-log follow-ups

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
kinds, a written duration and a gap-written start clock are kept, and
every range read (Graph `calendarView/delta` included) expands
occurrences. What is left:

- **[gaps] Edited occurrences: the remaining writers.** Graph and
  Google write per-slot edits (`Event::overrides`, rules in
  `src/recurrence/overrides.rs`) and every listener reads them. Still
  missing:
  - CalDAV PUT ingest of detached `RECURRENCE-ID` VEVENTs. bifrost's
    CalDAV writer edits detached VEVENTs, and a multi-VEVENT PUT is
    400 today. Diff each detached VEVENT against its GENERATED slot (not
    the master's DTSTART) and against the stored edit, so a value equal
    to what it was keeps its inherit or explicit state; resolve the
    RECURRENCE-ID through the slot's civil aliases, refuse two claiming
    one slot, and treat an absent property the master has as an
    explicit clear. Decide detached-only resources and `RANGE`.
  - JMAP `recurrenceOverrides` patch writes (create, update, whole-map
    and `recurrenceOverrides/<key>` paths), with keys resolved through
    slot lookup. The zone / kind exclusion re-keying in
    `jmap_calendar::apply_event_update` should go through the same
    lookup.
  - TOML / Lua authoring of edits, including change-script ops, with an
    inherit-vs-clear spelling that does not lean on Lua `nil` or TOML
    absence.
  - Google's unexpanded (no `singleEvents`) list serves masters only,
    so an edit reaches an unexpanded sync client as nothing but a moved
    `etag`. Serving exception rows needs a per-sync history of which
    rows a client saw, to withdraw one whose edit was dropped without
    suppressing the restored instance. bifrost reads Google only through
    `singleEvents=true`.
- **[gaps] A start on the second side of a DST fold is served as the
  first.** CalDAV `DTSTART;TZID=` and JMAP `start` spell an instant by
  its wall clock in the event's zone, and a later-fold instant reads
  back as the earlier one an hour off. It applies to single events
  today and to a Google-moved edited occurrence. Emit such a time in
  UTC (CalDAV) or keep the written side (JMAP has no offset slot).
- **Graph `calendarView/delta` replay.** A round reports only the net
  difference between two snapshots of its window, never Graph's extra
  tombstones for activity outside the window nor replays of
  intermediate changes. No consumer flow is known to depend on either.
- **[gaps] Floating CalDAV date-times are read as UTC.** A floating
  DTSTART / DTEND (no TZID, no `Z`) on PUT is stored as a UTC instant,
  and an authored `raw_ical` master or override with floating times is
  timed as UTC by the REPORT evaluator (`vevent_timings` in
  `src/caldav/ical.rs`). RFC 4791 reads floating times in the
  collection zone (`Calendar::time_zone`, now the REPORT fallback for
  DATE values). Needs a floating value kind on the stored event (it
  must stay floating on read back, not turn into a zoned event).
  bifrost writes TZID or DATE values, never floating ones.
