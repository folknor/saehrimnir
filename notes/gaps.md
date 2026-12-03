# sæhrimnir gap analysis: bifrost wire surface vs mock coverage

Proactive audit (2026-06-19). For each wire-bearing bifrost crate we
enumerated what bifrost's client actually emits and cross-referenced
sæhrimnir's implementation, to find calls that would hit
`unknownMethod` / `BAD` / `404` / a catchall before the bifrost devs
do.

- **Source of truth:** `research/bifrost/crates/*` (the client we are
  migrating TO).
- **`research/` is gitignored** (vendored scratch); citations below
  point into it for verification but it is not part of the tree.

**Severity model** (the lens that matters here, learned from the
Thread/get cutover):

- **P0 open-blocker** - emitted during account *open / discovery*. A
  failure means the account never opens (how `Thread/get` hard-failed
  with `Wire(Jmap(UnknownMethod))`). Most important.
- **P1 sync-path** - emitted during normal initial/delta sync or core
  read/write. Failure breaks that sync flow.
- **P2 edge** - write-back, optional args/filters, opt-in features.

Effort: S = small (route/attr/field), M = medium (handler + projection),
L = large (subsystem).

---

## Fix-first (cross-protocol priority)

| # | Gap | Protocol | Sev | Effort |
|---|---|---|---|---|
| 1 | ~~`GET /v1.0/me` (profile root) MISSING -> no Graph account opens at all~~ **DONE** (`src/graph/profile.rs`) | Graph | P0 | S |
| 2 | ~~IMAP `FETCH` parser rejects `ENVELOPE` + `MODSEQ` -> initial inventory FETCH returns `BAD`~~ **DONE** (`src/imap.rs`) | IMAP | P0 (conditional) | M |
| 3 | ~~`Thread/changes` MISSING -> first delta cycle after open fails~~ **DONE** (`src/jmap.rs`) | JMAP | P1 | S |
| 6 | ~~People `GET /v1/people/{id}` (single) + `contactGroups.list` (drives `address_books_list`)~~ **DONE** (`src/people/contacts.rs`: single-GET, `GET /v1/contactGroups`, backed `otherContacts`, `people:listDirectoryPeople` / `searchDirectoryPeople` GAL) | Google | P1 | M |
| 7 | ~~`CalendarEvent/query` MISSING -> JMAP calendar read path (query-based) cannot run~~ **DONE** (`src/jmap_calendar.rs`) | JMAP | P1 | M |
| 8 | ~~No CardDAV surface at all~~ **DONE** (`src/carddav/`: discovery chain, addressbook listing + ctag, multiget/query REPORT, PUT/DELETE, malformed-vCard `failed_ids` affordance; `--carddav-port` + `CARDDAV` sentinel) | CardDAV | P1 | M |

Items 1 and 2 are true open/initial-sync blockers and should land
first. SMTP is essentially clean.

---

## JMAP (`src/jmap.rs`, `jmap_calendar.rs`, `jmap_contacts.rs`)

**P0: none.** Open path (`research/bifrost/.../jmap/src/sync/factory.rs::open`)
drives only `Email/get` (empty-ids state probe), `Mailbox/get`,
`Thread/get`, and reads session capabilities - all implemented.
`Principal/get` is gated on the `principals` capability, which is now
advertised (with a per-account `principals:owner`) so a shared /
foreign mailbox's owner email resolves; served by
`src/jmap_principals.rs`.

### P1

| Method | bifrost evidence | sæhrimnir status | Effort |
|---|---|---|---|
| `Thread/changes` | `sync/changes.rs:239-253`, driven for the Thread cursor scope seeded at `factory.rs:214-221`; fires unconditionally on the first delta cycle after open | **DONE** - the shared JMAP `/changes` handler (`Fixture::jmap_changes`) projects each touched email's JMAP visibility at both ends of the window onto its thread (created / destroyed / membership-updated), tombstones included | S (shipped) |
| `CalendarEvent/query` | `sync/calendar_ops.rs:52-60` (`events_in_range`), the core calendar read; gated on `calendars` capability | **DONE** - `src/jmap_calendar.rs::calendar_event_query`: AND FilterOperator of `inCalendar`/`after`/`before`/`text`, `position`/`limit`/`calculateTotal`, start-sorted | M (shipped) |

### P2

| Method | bifrost evidence | sæhrimnir status | Effort |
|---|---|---|---|
| Whole-message blob download (`blob-{id}` / `blob-{id}-text`) | `sync/blob.rs:55-113` (`Email/get` BlobId -> `download(blob-{id})`); cap `open_raw_rfc822` unconditional | **DONE** - `download` (`src/routes.rs`) now serves the assembled RFC822 (`crate::imap::assembled_rfc822`) for `blob-{id}` and the body text for `blob-{id}-text`, before the `attachments[].blob_id` scan. Unblocks the JMAP MDN read-receipt detect path (`Disposition-Notification-To` scan over the whole raw) | S (shipped) |
| `Email/set` create drops the HTML body part | `sync/pim/body.rs` sends a text/html leaf (under `multipart/alternative` beside text/plain) on a rich send | Attachments from `Blob/upload` are now stored, but the text/html leaf is accepted and not stored: the fixture `Body` has one variant, `Text`, matched exhaustively by the IMAP, Gmail and Graph projections, so an HTML part needs a body model those three render (multipart/alternative on IMAP `BODY[]` / `BODYSTRUCTURE`, a Gmail `text/html` payload leaf, Graph `body.contentType`). The same model is what TODO.md's `body_html` fixture field needs. An HTML-only create stores an empty text body | M |
| Structured `from` / `to` hold one address | - | `Email.from` is a single `Address` and a raw delivery's `to` keeps only the first To mailbox, so a create with two From mailboxes is refused, and IMAP `ENVELOPE` (built from `email.from` / `email.to`) and every other projection reading the structured slots rather than the header block serve only the first for a raw message. JMAP `Email/get` now reads `from` / `to` of a raw message from its header block (every mailbox). Widening the canonical slots touches the IMAP, Graph and Gmail projections | M |

### Driven-but-unused note (not gaps)
bifrost's NEW client does **not** drive `Calendar/changes`,
`CalendarEvent/changes`, or `ContactCard/changes` - its calendar read
is `CalendarEvent/query` and its contacts delta is query-based. Those
three `*/changes` handlers we built served the retired legacy client;
now that bifrost has taken over they are dead weight from its POV.

---

## IMAP (`src/imap.rs`) - hand-verified against both trees

Open/sync, compose (`APPEND`) and shared-folder writes (including
cross-owner `UID COPY` / `UID MOVE`) are served; what remains is the
accepted residual below and the APPEND byte limits in `TODO.md`.

**ACCEPTED: only IDLE announces external mailbox changes.** IDLE diffs
the session's announced view on entry and on wake. NOOP and other
command boundaries emit no catch-up notifications. UID command
responses use live sequence numbers, which can disagree with the
client's last announced map. Command-boundary announcements were
deferred because bifrost's FETCH and STORE consumers drop unrelated
unsolicited FETCH responses (bifrost#9).

### Intentional omissions confirmed safe
Plain (non-`UID`) `MOVE`, `NOTIFY`, and `COMPRESS` return `BAD`;
bifrost moves with `UID MOVE` and needs neither of the others. SASL mechanism ladder order is
irrelevant because the mock accepts any mechanism.

---

## SMTP (`src/smtp.rs`) - essentially clean

The default-driven submission path (greeting -> EHLO -> AUTH
PLAIN/XOAUTH2 -> MAIL/RCPT/DATA, optional STARTTLS, connection-drop in
place of QUIT) is fully serviced.

**Config-pairing note (not a gap):** bifrost refuses AUTH on an
unencrypted socket unless the harness selects `SubmissionTls::Plaintext`
(`research/bifrost/.../imap/src/account/submission.rs:198-200`,
`mod.rs:345-358`). A plaintext sæhrimnir is only auth-compatible under
`SubmissionTls::Plaintext`; under StartTls/Implicit the AUTH is refused
client-side pre-wire.

---

## Microsoft Graph (`src/graph/`)

**P0 - this is the worst single finding in the whole audit.**

| METHOD path | bifrost evidence | sæhrimnir status | Effort |
|---|---|---|---|
| `GET /v1.0/me?$select=displayName,mail,userPrincipalName` (+ `/users/{id}?$select=...` for shared) | the FIRST call `GraphAccountFactory::open` makes (`research/bifrost/.../graph/src/account/mod.rs:290`, `api.rs:6-12`) | **DONE** - `src/graph/profile.rs` serves `/v1.0/me` (bearer-resolved) + `/v1.0/users/{id}` (named, `me` alias, unknown 404), projecting `id`/`displayName`/`mail`/`userPrincipalName` | S (shipped) |

### P1

| METHOD path | bifrost evidence | sæhrimnir status | Effort |
|---|---|---|---|
| `GET /v1.0/me/messages/{id}?$select=...` (single message) | `get.rs:317-321` (inside $batch), `pim.rs:903-924` (read-modify-write) | **DONE** - `src/graph/mail.rs::get_message_impl` (+ `/users/{user}` twin), reuses `message_value`; shared `message_get_value` also feeds `$batch` | M (shipped) |
| `GET /v1.0/me/messages?$select=...&$filter=conversationId eq '...'&$top=50` (collection + thread) | `pim.rs:932-944`, `search_url` `pim.rs:1487+` | **DONE** - `src/graph/mail.rs::list_messages_collection_impl` (account-wide, honours `conversationId` filter -> `thread_id`, `$top`/`$skiptoken` paging) | M (shipped) |
| `GET /v1.0/me/messages/{id}/$value` (assembled RFC822) | `blob.rs:198,259-266` (the only honest body path; metadata hydration defers real bytes here) | **DONE** - `src/graph/mail.rs::get_message_value_impl` reuses `crate::imap::assembled_rfc822` (multipart when attachments present) | M (shipped) |
| `GET /v1.0/me/calendars/{id}/calendarView?startDateTime=&endDateTime=...` (non-delta range) | `calendar.rs:75-80` (`events_in_range`) | **DONE** - `src/graph/calendar.rs::calendar_view_impl` (+ `/users/{u}` twin); coarse `[start, end)` overlap filter, `$top`/`$skiptoken` paging | S (shipped) |
| `GET /v1.0/me/contacts?$select=...&$top=N` (folder-agnostic list) | `contacts.rs:351,396` (`contacts_path` with no/`default` book) | **DONE** - `src/graph/contacts.rs::list_all_contacts_impl` (+ `/users/{u}` twin); account-wide across folders, `$top`/`$skiptoken` paging | S (shipped) |

### P2
**OPEN: ambiguous-create draft recovery.** When bifrost's Graph send
cannot tell whether its draft create landed, it looks the draft up by
a marker it stamped on the create (`pim/send.rs::resolve_send_draft`:
`GET .../messages?$filter=singleValueExtendedProperties/any(ep:ep/id
eq '<BifrostSendDraft id>' and ep/value eq '<token>')&$top=2`, requiring
exactly one `isDraft` row). The mock's JSON draft create does not
persist arbitrary single-value extended properties (the fixture `Email`
has slots only for the two reaction properties), so the lookup is
answered 400 as an unmodelled lambda: recovery fails loudly instead of
resolving an unrelated draft. Closing it needs a generic
extended-property slot on `Email` filled by the create, and the
`$filter` evaluator matching both comparisons against the SAME
property entry. Found while landing message search (2026-12-03).

**DONE:** message writeback - `PATCH /me/messages/{id}` (`isRead` /
`flag.flagStatus` / `categories` mapped to fixture keywords;
`importance` accepted but not stored), `DELETE /me/messages/{id}`
(UID-retiring permanent delete + `email_destroyed`), and
`POST /me/messages/{id}/move` (`destinationId` re-parent + UID sync).
`src/graph/mail.rs`.

**DONE:** PATCH/DELETE/move as `$batch` sub-requests - the batch
handler holds one write guard and routes each sub-request through the
shared message cores, so bifrost's batched writes (it routes message
mutations through `$batch`, not the direct endpoints) work
end-to-end.

**DONE:** mailFolder CRUD - `src/graph/mail.rs`: POST create
(top-level + childFolders), PATCH rename, POST `/move`, DELETE,
mutating the shared `Mailbox` set with `mailbox_*` transitions.

**DONE:** contact write verbs (`POST`/`PATCH`/`DELETE`, default +
folder-scoped) + the contact list `$filter=emailAddresses/any(...)`
- `src/graph/contacts.rs`, mutating the shared `Contact` set with
`contact_*` transitions.

**DONE:** event RSVP actions (`POST /me/events/{id}/{accept|decline|
tentativelyAccept}` -> 202, accept-and-ignore) and GAL directory
search (`GET /users` + `/me/users` with `startswith` filter over
accounts) - `src/graph/calendar.rs` + `src/graph/profile.rs`.

**DONE (accept-and-ignore stubs, `src/graph/settings.rs`):**
`mailboxSettings` (vacation: GET disabled, PATCH echoes),
`messageRules` (inbox filters: empty list + create/patch/delete
stubs), `POST /subscriptions` + renew/delete (webhook push, opt-in).
None durably stored - no fixture slot.

**DONE:** mail draft create + send - `POST /me/messages` stores a
`$draft` Email in the Drafts-role mailbox (or first mailbox) and
`POST /me/messages/{id}/send` files it into the Sent-role mailbox
(drops `$draft`) so a follow-up `messages/delta` reflects the sent
copy. bifrost's send path is create-draft-then-send, not `/sendMail`.
`src/graph/mail.rs`. The draft-create handler branches on
`Content-Type`: `application/json` is bifrost's structured compose;
`text/plain` is its raw-MIME import (`send_raw_message`, the channel
ratatoskr's MDN read-receipt dispatch uses) carrying the STANDARD
base64 of the RFC822 octets, which `create_draft_mime_core` parses
into the draft (addressed per the MIME `To:`). The shared send path
then files it into Sent.

The Graph write tier is now complete - every gap the audit
identified (P0 / P1 read+sync AND the P2 write surface) is closed.

### Confirmed safe (do not flag)
Standalone `attachment_upload` (bifrost returns Unsupported before the
wire), `/groups` +
`/me/memberOf` (implemented and not even required), `masterCategories`
(implemented; bifrost sets categories via `$batch` PATCH, not this
endpoint).

### P2: OneDrive attachment hosting (`host_attachment`)
Previously listed as safe; it is driven. An over-limit attachment goes
through bifrost's `host_attachment` (`crates/graph/src/account/cloud.rs`):
`POST {prefix}/drive/root:/Attachments/{name}:/createUploadSession`,
ranged PUTs to the returned `uploadUrl`, then
`POST {prefix}/drive/items/{id}/createLink`. All three fall to the Graph
404 catchall. Fix lives in `src/graph/`.

---

## Google APIs (`src/gmail/`, `src/gcal/`, `src/people/`)

**P0: none.** Open is `users.getProfile`; discovery/inventory/changes
use `/labels`, `/messages` list + metadata, `getProfile`, `/history` -
all routed. Gaps are on the PIM / contacts / write paths.

### P1

| METHOD path | sub-API | bifrost evidence | sæhrimnir status | Effort |
|---|---|---|---|---|
| `GET /v1/people/{resourceName}?personFields=...` (single) | People | `contacts.rs:213-227` (`get_person`); also the etag prefetch before `updateContact` | **DONE** - `src/people/contacts.rs::get_person` on `/v1/people/{spec}`; bifrost keeps the resource name's slash literal (older callers sent `people%2F{id}`), handler strips the `people/` prefix via `fixture_contact_id` (a bare id still resolves); `{id}:verb` forms keep PATCH/DELETE. Unblocks `contact_get` + the update etag prefetch | M (shipped) |
| `GET /v1/contactGroups?groupFields=...` | People | `contacts.rs` (drives `address_books_list`) | **DONE** - `src/people/contacts.rs::list_contact_groups` projects the fixture `[[contact_group]]` rows; `serialize_person` emits per-Person `memberships[]` | M (shipped) |

### P2
Gmail drafts (`POST /drafts`, `GET` / `PUT` / `DELETE /drafts/{id}`,
`POST /drafts/send`), settings filters (`GET` / `POST /settings/filters`,
`DELETE /settings/filters/{id}`) and `GET` / `PUT /settings/vacation` -
all driven by bifrost's `gmail/api.rs`, all still falling to the Gmail
404 catchall. People photo verbs are refused (no photo slot on the
fixture `Contact`); tracked in TODO.md with the rest of the Contact
model growth.

### Confirmed safe / dead mock surface
People `syncToken`/410 machinery (bifrost full-pages connections and
never sends a sync token);
Calendar `syncToken` (bifrost pages via `pageToken`, recovers via
`timeMin`/`timeMax`).

---

## CalDAV (`src/caldav/`)

Discovery, write-back, the RFC 6578 sync cursor (`sync-token` +
`sync-collection`) and calendar-query text filtering all match what
bifrost drives; see `reference/ratatoskr-caldav-surface.md`.

### P2
Beyond RFC 6638 RSVP discovery and outbox reply logging, the scheduling
gaps are the inbox, schedule-response XML, and delivery to the organizer.

**OPEN: an event ETag (and calendar CTag) can revert to an earlier
value after change-log eviction.** `event_etag` / `calendar_ctag`
(`src/caldav/mod.rs`) are the newest RETAINED transition touching the
resource, falling back to the change-log seed when none is retained.
Once an account's bounded ring (256 transitions) drops the transition
that last touched an event, its ETag goes back to `"{seed}/{id}"` -
the value it had at load - while its bytes differ from the load-time
event. A client holding the load-time ETag (offline across the update
and the eviction) sees an unchanged validator and keeps stale data;
an `If-Match` with that old tag also matches again. The reference doc
promises the value changes when the resource changes. Needs a durable
per-record revision (kept outside the bounded ring, rewound with
`/test/fixture/reset`) or a validator derived from the served
representation. CardDAV's contact ETag / address-book CTag derive the
same way and share the hole.

### Confirmed safe
PROPPATCH (never sent), ACLs, MKCALENDAR (we implement it; bifrost
never sends it), If-Match/If-None-Match on PUT/DELETE (fully covered),
OPTIONS (bifrost never sends), calendar-color namespace (bifrost parses
namespace-agnostically).

---

## Summary

Progress as of this pass (see the per-protocol tables above for the
shipped commits):

- **Both true blockers fixed:** Graph `GET /v1.0/me` and IMAP `FETCH
  ENVELOPE`/`MODSEQ`. Graph accounts now open and run initial mail
  sync against the mock.
- **JMAP:** `Thread/changes` + `CalendarEvent/query` shipped - the
  basic-mail-after-open and calendar-read gaps are closed.
- **Graph is COMPLETE - read/sync AND write.** Reads: profile,
  single-message GET, `$value`, `POST /$batch` (hydration + write
  sub-requests), `/me/messages` collection, `calendarView` range,
  `/me/contacts` list, GAL `/users` search. Writes: message
  PATCH/DELETE/move (direct + `$batch`), mailFolder CRUD, contact
  CRUD + email `$filter`, event RSVP, draft create + send, and the
  accept-and-ignore stubs (mailboxSettings, messageRules,
  `/subscriptions`). OneDrive attachment hosting is still missing (see
  the Graph P2 entry); EWS public folders are served on their own
  listener (`src/ews/`), reads and the public-mail write set.
- **Google:** People single-GET, `GET /v1/contactGroups`
  (address-book enumeration), fixture-backed `otherContacts`, and
  `people:listDirectoryPeople` / `searchDirectoryPeople` (GAL, with
  personal-account 403 -> empty) all shipped. Contact write-back now
  durably stores phone / org / notes.
- **SMTP** is clean, including `FUTURERELEASE` advertisement.
- **CalDAV** discovery, write-back, RFC 6578 sync and calendar-query
  text filtering are served; what remains is scheduling delivery and
  the validator-after-eviction hole in the CalDAV section.
- **CardDAV** shipped (`src/carddav/`): the PROPFIND discovery chain,
  addressbook collection listing with CS:getctag, Depth:0 ctag
  short-circuit, `addressbook-multiget` + `addressbook-query` REPORTs,
  and PUT (If-None-Match / If-Match) / DELETE, all routed through
  `Fixture::mutate` so a CardDAV write surfaces in the cross-provider
  change_log. A contact flagged `malformed_vcard` serves an
  unparseable body to drive bifrost's `Page::failed_ids` path.
