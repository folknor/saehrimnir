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
- **Gmail `CATEGORY_*` labels are unmodelled.** Refused on write and
  never listed; no consumer path sends one it did not learn from
  `labels.list`.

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

The refused surface (scheduling inbox / delivery, PROPPATCH, ACLs,
free-busy, `param-filter`, ...) is listed in
`reference/ratatoskr-caldav-surface.md` "Out of scope for v0"; bifrost
drives none of it. Two pieces bifrost does drive:

- **RDATE is refused on PUT.** bifrost reads and writes RDATE, so a
  series it writes with one is 400, and a raw body with one falls back
  to structured timing on REPORT.
- **VALARM content beyond the stored subset is refused on PUT.**
  bifrost splices an authored raw body's alarms back into its PUT, so a
  scalar edit of such an event is 400.

## Lua dynamic surface

Phase 2 callbacks (`on(protocol, command, fn)`) are wired across all
five protocols, mapped via `Override::Tagged { status, message }`.
Every Gmail route but co-mounted Drive consults a hook (see
`reference/ratatoskr-gmail-surface.md` § "Lua hooks"), and so do the
gcal mutating verbs (`create_event`, `patch_event`, `delete_event`,
`move_event`; see `reference/ratatoskr-gcal-surface.md`).

## Calendar time zones and durations

Stored event times are real instants, except floating CalDAV
endpoints, which are civil labels each reader frames; `Event::time_zone`
is the written zone every projection anchors to (every protocol's write
stores it, CalDAV PUT included). UNTIL and EXDATE keep their value
kinds, a written duration and a gap-written start clock are kept, and
every range read (Graph `calendarView/delta` included) expands
occurrences. What is left:

- **[gaps] Later-fold instants can read back on the earlier side.**
  CalDAV retains each written endpoint's zone. An instant imported on
  the later side of a fold in its own named zone remains ambiguous on
  CalDAV and JMAP (see the CalDAV "DST folds" and JMAP "Durations"
  surface docs).
- **[gaps] A zoned series' floating UNTIL disagrees across a fold.**
  A timed series written with a local `until` (JMAP) keeps it as
  `Until::Floating`. The expander admits up to
  `Until::last_instant` (the latest instant whose wall clock reads at
  or before it), but `Until::lowered` puts the earlier fold side on the
  iCalendar wire (CalDAV RRULE, Google `recurrence`). For an Oslo
  autumn UNTIL of 02:30, a 02:45 first-side occurrence is generated
  structurally but excluded by the served UTC UNTIL. Since CalDAV
  REPORTs now evaluate the served body, CalDAV and the structured
  readers (Graph, Google, JMAP) can disagree on that one occurrence.
  Pick one cutoff for both (`src/recurrence.rs`). A floating SERIES is
  unaffected (its UNTIL is compared civilly), and committing one in a
  zone already stores the `last_instant` bound.
