# Fixture format

Pass one UTF-8 file to `--fixture PATH`. A lowercase `.lua` extension
selects [Lua](lua.md). Every other extension selects TOML. Both formats
can declare data, scripted changes and request triggers. Each listener
shows the same underlying resources through its own wire format.

## First fixture

Save this as `inbox.toml`. The required top-level fields are a name
and at least one account. This example adds an Inbox, a message and a
step to mark it read.

```toml
name = "inbox"

[[account]]
id = "account-1"
name = "test@example.com"

[[mailbox]]
id = "mb-inbox"
name = "Inbox"
role = "inbox"

[[email]]
id = "e1"
mailbox_ids = ["mb-inbox"]
received_at = "2026-01-15T10:00:00Z"
from = "alice@example.com"
subject = "Welcome"
body_text = "Hello"

[[change]]
id = "read"
email_update = [{ id = "e1", keywords = ["$seen"] }]
```

[Start the server](orchestration.md) with this file, then send
`{"expect":"read"}` as JSON to `POST /test/fixture/step` on the JMAP port.
Check `GET /test/snapshot-state` for `"$seen"`. Use
`POST /test/fixture/reset` to replay the step.

The examples below show individual sections. Put top-level keys before
any tables. In TOML, a key after a table header belongs to that table
until the next header. Quote timestamps and check field names carefully.
Many tables ignore unknown keys.

| To stage | Read |
|---|---|
| Accounts and authentication | [Accounts](#top-level), [OAuth](#oauth-optional), [discovery](protocols/discovery.md), [EWS redirects](#autodiscover-redirects-optional) |
| Mail and files | [Mailboxes](#mailboxes), [emails](#emails), [timestamps](#timestamps), [downloads](downloads.md) |
| Calendars and people | [Calendars and events](#calendars-and-events-optional), [contacts](#contact-folders-and-contacts-optional), [categories](#master-categories-optional), [groups](#groups-optional) |
| Sending and sharing | [Sending identities](#sending-identities-optional), [ACLs](#shared-folder-acls-optional), [public folders](#ews-public-folders-optional) |
| Server behavior | [Server quirks](#server-quirks), [SMTP and IMAP](#smtp-and-imap-settings), [JMAP](#jmap-server-capabilities-optional), [CalDAV](#caldav-server-capabilities-optional), [SMTP filing](#smtp-provider-behaviour-optional) |
| Changes during sync | [Steps](#incremental-change-scripts), [request triggers](#request-ordered-change-triggers-optional), [Lua callbacks](lua.md#intercept-an-operation) |

## Top level

```toml
name = "jmap-small"

# Optional, default "fixture-state". The seed of every account's data
# state token: the bare seed until the account is first mutated, then
# `{seed}.{N}` with a per-account counter.
state = "fixture-state"

[[account]]
id = "account-1"
# Used as the JMAP account name, the address a client stores for the
# account, and the account's primary sending identity
# (see "Sending identities"). Must be a concrete RFC 5321 mailbox: it
# parses as one, its local part is not the bare
# `*` wildcard (`a*b@x` and `"*"@x` are fine), it holds exactly one
# `@` and no whitespace (the OAuth userinfo `email` claim serves it).
# Unique across accounts, compared
# case-insensitively: IMAP LOGIN, SMTP AUTH, EWS Autodiscover and the
# Graph `/users/{segment}` resolver look accounts up by name, and IMAP
# spells a shared mailbox `#user/<name>/<path>`, so the loader rejects
# a second account whose name differs only in case.
name = "test@example.com"
# true = the authenticating user's own account (the common case).
# false = a foreign / shared mailbox the user merely has access to;
# the JMAP session reports it as `isPersonal: false`. Nothing else in
# the mock branches on the flag - a non-personal account is served
# exactly like a personal one. Optional; defaults to true in both the
# TOML and Lua loaders.
is_personal = true
# primary = true     # optional for single-account fixtures (the lone
                     # entry is auto-promoted); required when more than
                     # one account is declared
# directory = true   # optional Google directory (GAL) access; see
                     # [[directory_person]] below
```

Multi-account fixtures repeat the `[[account]]` block. Exactly one
entry is the primary account: a lone account is promoted
automatically, while several require exactly one `primary = true`
(none, or more than one, is a load error). An account id cannot
match another account's name under ASCII case folding. It can match
its own name. With auth enforcement off, requests scoped by bearer
fall back to the primary when the token is absent or unknown.
JMAP advertises every declared account in the
session resource and honours the request's `accountId`; the other
protocols scope by bearer, login or path as their surface docs say.

For the initial dataset, mailboxes, calendars, contact folders and
categories default to the primary account. On a secondary account
specify `account_id` even on child mailboxes and child contact folders.
For example, see [multi-account-small.toml](../fixtures/multi-account-small.toml).

- A declared `account_id` must match one of the declared
  `[[account]]` ids.
- Children inherit from parents: events take their calendar's
  account, contacts take their folder's account, emails take
  their first mailbox's account (and reject straddling
  mailboxes across accounts).
- Mailbox / contact-folder hierarchies (parent / child) must
  share an account.

The fixture `name` identifies the run in admin responses. It can
differ from the filename.

## Server quirks

Use a quirk to test how a client handles a specific server behaviour
throughout a run. All switches default to `false`. They apply across
the fixture's accounts and survive [reset](orchestration.md#reset-between-runs).
They never change which account owns a resource. Each switch is
independent. An unknown group or option inside `quirks`, or a value
other than a boolean for a switch, fails loading.

For example, to test an invalid mailbox order and an interrupted
download, add these tables to a fixture.

```toml
[quirks.fixture]
out_of_range_sort_order = true

[quirks.downloads]
truncate_at_zero = true
```

In Lua, put all groups in one call. The order relative to other
builders does not matter.

```lua
quirks({
    fixture = { out_of_range_sort_order = true },
    downloads = { truncate_at_zero = true }
})
```

Set `sort_order = -1` on a mailbox and `truncate_at = 0` on a nonempty
download to trigger these behaviours. For a ready-to-run example,
load [quirks.toml](../fixtures/quirks.toml) or [quirks.lua](../fixtures/quirks.lua).

- Check `Mailbox/get` before and after stepping `change`. The Inbox
  order goes from -1 to -2. Trying the same update through `Mailbox/set`
  gives `invalidProperties` because only the fixture switch is on.
- Fetch `/files/cut`. The response announces 100 bytes but sends none.
- Read email `first` with `Email/get` to see the capital W in `Work`.
  Request `STATUS INBOX (MESSAGES UIDVALIDITY)` over IMAP to see the
  message count alone.
- In Graph or Google Calendar, PATCH the end of
  `sync_20260115T090000Z` to `2026-01-15T08:00:00Z`. Read the
  occurrence back. It starts at 09:00 UTC and ends an hour earlier.

For a failure on a particular request, use a [Lua callback](lua.md#intercept-an-operation).
For a change between pages, use a [request trigger](#request-ordered-change-triggers-optional).
For delays or temporary JMAP open failures, use the
[admin controls](orchestration.md#inject-delays-and-failures).

### Fixture data and downloads

| Group | Switch | Effect when true |
|---|---|---|
| `fixture` | `out_of_range_sort_order` | Allow signed 64-bit orders on initial mailboxes and scripted creates and updates. |
| `fixture` | `duplicate_attachment_ids` | Allow different emails in one account to reuse an authored attachment `blob_id` at load or during `email_create`. JMAP downloads return the first matching visible email's bytes in fixture order, even if the requested filename matches a later one. |
| `downloads` | `truncate_at_zero` | Allow [downloads](downloads.md) to fail before the first byte. |
| `downloads` | `empty_suffix_206` | Answer a positive suffix range on an empty file with a contradictory 206. |

### JMAP quirks

| [JMAP](protocols/jmap.md#server-quirks) switch under `[quirks.jmap]` | Effect when true |
|---|---|
| `stored_keyword_spelling` | Return keywords as stored and preserve case variants in full keyword maps. |
| `case_sensitive_keyword_patches` | Match individual keyword paths by exact case. Removing `work` can leave `Work` behind. |
| `ignore_share_with` | Accept mailbox sharing edits without granting access. |
| `default_malformed_mailbox_fields` | Use defaults for mistyped role, subscription and order fields on mailbox creation. |
| `ignore_extra_mailbox_properties` | Discard unknown and server-set fields on mailbox creation. Sharing has its own switch. |
| `out_of_range_sort_order` | Accept any signed 64-bit `sortOrder` in `Mailbox/set`. Fixture values and steps have a separate switch. |
| `ignore_extra_import_properties` | Discard unsupported properties on `Email/import` items. |
| `ignore_non_map_keywords` | Treat a non-object `keywords` as absent on email creation or import. |
| `ignore_malformed_set_buckets` | Skip non-object `create` or `update` arguments in Email, Mailbox, CalendarEvent and ContactCard set calls. Other operations, including destroys, still run. |
| `empty_invalid_import` | Return an empty import result for missing or non-object `emails`. |

### IMAP quirks

| [IMAP](protocols/imap.md#imap-quirks) switch under `[quirks.imap]` | Effect when true |
|---|---|
| `partial_status` | Ignore unknown STATUS items and trailing arguments. The returned list can be empty. |
| `omit_status_uidvalidity` | Omit UIDVALIDITY from STATUS even when requested. |
| `close_without_expunge` | Deselect on CLOSE and leave messages marked for deletion in place. |
| `defer_read_updates` | Hold back unsolicited membership and flag updates during polls and reads. |
| `omit_header_separator` | Omit the final blank line from fetched header and MIME sections. |
| `reject_header_fields` | Reject UID FETCH requests for HEADER.FIELDS or HEADER.FIELDS.NOT with BAD. |
| `reject_non_sync_literals` | Reject non-synchronizing literals even when advertised. |
| `conflicting_literals` | Allow both LITERAL+ and LITERAL- in a [capability list](protocols/imap.md#fixture-controls). The first controls framing. |
| `lenient_login` | In a single-account fixture, accept LOGIN with a missing password or unquoted password containing `*` or `%`. |
| `lenient_plain` | In a single-account fixture, accept some malformed PLAIN payloads, including an empty password. |

### Microsoft Graph quirks

| [Graph](protocols/graph.md) switch under `[quirks.graph]` | Effect when true |
|---|---|
| `client_category_ids` | Accept a unique client id when creating a [master category](protocols/graph.md#master-categories). |
| `rename_categories` | Allow a category rename. Message keywords keep the old spelling. |
| `lossy_message_categories` | Ignore a non-array `categories` on message PATCH and discard invalid or reserved entries in an array. |
| `lossy_attendees` | Ignore a non-array attendee list, skip invalid addresses and default malformed name, type or RSVP fields. |
| `reversed_timed_events` | Accept an earlier end on a timed event, series or [individual occurrence](protocols/graph.md#edited-occurrences). |
| `lenient_recurrence` | Treat malformed optional [recurrence fields](protocols/graph.md#recurrence) as omitted. |
| `unbounded_numbered_range` | Repeat indefinitely for a numbered range with a missing or invalid count. |
| `yearly_day_in_every_month` | Repeat an absolute yearly pattern with a day but no month in every matching month of each selected year. |
| `omit_calendar_top` | Drop `$top` from event and calendarView next links. The next page uses the default size. |

### EWS quirks

| [EWS](protocols/ews.md) switch under `[quirks.ews]` | Effect when true |
|---|---|
| `stable_move_ids` | Keep the message handle on single-folder moves within an account, including in [streaming events](protocols/ews.md#streaming-notifications) and [Graph translation](protocols/graph.md#translateexchangeids). |
| `legacy_message_addresses` | Show message addresses on legacy [public items](protocols/ews.md#public-mail-fields) in calendar or contact folders. |
| `partial_update_item` | Skip unknown EWS actions alongside supported edits in the same UpdateItem change. |

### Gmail quirks

| [Gmail](protocols/gmail.md) switch under `[quirks.gmail]` | Effect when true |
|---|---|
| `silent_watch` | Skip the initial notification on [watch registration or renewal](protocols/gmail.md#push-notifications). |
| `unfiltered_watch` | Publish every watched account's Gmail history changes regardless of its watch label filters. |
| `search_by_label_id` | Try an exact label id before display names in `label:` searches. |
| `ignore_label_ids` | Ignore `labelIds` on message and thread lists. The search query still applies. |
| `drop_invalid_colors` | Treat an invalid [label color](protocols/gmail.md#user-labels) as null, clearing any previous color. |

### Google Calendar quirks

| [Google Calendar](protocols/gcal.md#read-and-write-one-event) switch under `[quirks.gcal]` | Effect when true |
|---|---|
| `allow_reversed_spans` | Accept an earlier end on timed and all-day events, including individual occurrences. |
| `allow_zero_day_events` | Accept the same all-day date at both ends. |
| `skip_invalid_attendees` | Skip attendee entries without a valid email address. |
| `ignore_non_array_attendees` | Treat a non-array attendee list as omitted. |
| `drop_invalid_organizer` | Treat an invalid organizer as absent on create or cleared on PATCH. An instance cannot change organizer. |

### CalDAV quirks

| [CalDAV](protocols/caldav.md#what-a-put-stores) switch under `[quirks.caldav]` | Effect when true |
|---|---|
| `drop_unmodelled_properties` | Discard extra VCALENDAR and VEVENT lines such as URL and ATTACH on PUT. |
| `drop_unsupported_parameters` | Accept and discard unsupported parameters on structured VEVENT properties. |

## SMTP and IMAP settings

Use optional `[smtp]` and `[imap]` tables in TOML or the corresponding
`smtp({...})` and `imap({...})` calls in Lua. Each Lua call may
appear once. The options compose independently and omitted options
use the standard mock behavior. In Lua, nest a reply rule as
`smtp({ post_auth_ehlo = { commands = {"NOOP"}, replies = {"421 closing"}, disconnect = true } })`.

See the [IMAP](protocols/imap.md#fixture-controls) and
[SMTP](protocols/smtp.md#fixture-controls) wire contracts and the
example in `fixtures/altibox.toml`.

## Mailboxes

```toml
[[mailbox]]
id = "mbx-inbox"
name = "Inbox"
role = "inbox"           # optional; one of: inbox, archive, drafts, sent, trash, junk, important
# parent_id = "mbx-parent" # optional; must reference another mailbox id in this fixture
sort_order = 0           # optional
is_subscribed = true     # optional; defaults to true
```

Validation at load time:

- `id` is non-empty and unique across mailboxes.
- `role`, if present, is one of the seven recognized values.
- `parent_id`, if present, references an existing mailbox.
- Parents stay in the child's account and form an acyclic tree.
- Names are non-empty and contain no NUL. Siblings have unique names
  under the ASCII casemap. Each role has at most one mailbox per account.
- Projected IMAP paths and mailbox-backed Gmail label names are also
  unique per account under the ASCII casemap. For example a mailbox
  literally named `A/X` and a child `X` under `A` would both be named
  `A/X` in Gmail. A standalone slash name is valid and is escaped in
  IMAP. The same validation applies to the final tree after writes.

Use an integer from 0 through 2147483647 for `sort_order`
([RFC 8621 section 2](https://www.rfc-editor.org/rfc/rfc8621.html#section-2)).
JMAP reports 0 when you omit it. Two independent [switches](#server-quirks)
allow values outside this range.

- `quirks.fixture.out_of_range_sort_order` affects initial mailboxes and
  scripted `mailbox_create` at load time and `mailbox_update` at step time.
- `quirks.jmap.out_of_range_sort_order` affects client writes to
  `sortOrder` through [Mailbox/set](protocols/jmap.md#mailboxset).

A mailbox has no rights of its own: its owner holds every right (JMAP
`myRights` all true). Sharing with another account, and the rights that
grant carries, are declared by `[[acl]]` (see "Shared-folder ACLs").

## Emails

An authored email ID must be non-empty in both initial fixtures and
scripted creates. Graph's Exchange translation encodes the ID as a
non-empty hex payload, and the HTTP item routes use it as a path segment.

```toml
[[email]]
id = "email-001"
thread_id = "thread-1"           # optional; defaults to id
mailbox_ids = ["mbx-inbox"]      # required; each must exist
keywords = ["$seen"]             # optional; "$seen", "$flagged", or user labels;
                                 # "$deleted" is IMAP \Deleted, which hides
                                 # the message from JMAP entirely
gmail_category = "CATEGORY_SOCIAL" # optional; Gmail-only system label
graph_read_receipt_requested = true # optional Graph metadata, defaults to false
received_at = "2026-01-15T10:00:00Z"
sent_at = "2026-01-15T09:59:50Z" # optional; defaults to received_at
from = "alice@example.com"       # or { name = "Alice", email = "alice@example.com" }
to = ["bob@example.com"]
cc = []                          # optional
bcc = []                         # optional
reply_to = []                    # optional
subject = "Hello"
preview = "First message body."  # optional; defaults to truncated body_text
message_id = ["<001@example.com>"]   # optional; array per RFC
in_reply_to = ["<000@example.com>"]  # optional
references = ["<000@example.com>"]   # optional
# has_attachment is derived from the attachments unless supplied
# No `size` key: an email's size is the octet count of its assembled
# message (JMAP `size`, IMAP `RFC822.SIZE`, the `blob-<id>` download),
# derived at read time. Authoring one is a load error, since it could
# only contradict the bytes served.

# Structured body. Supply one or both fields.
body_text = "First message body."
body_html = "<p>First message body.</p>"

# Optional attachments. Each entry references a blob stored under the
# fixture file's parent directory; the loader reads the bytes at
# startup. `has_attachment` is auto-derived to true when any entry is
# present (declaring `has_attachment = false` while listing
# attachments is rejected).
[[email.attachment]]
blob_id = "blob-001"            # opaque, fixture-controlled. Echoed
                                # as the JMAP attachments[].blobId,
                                # the Gmail attachmentId, and the
                                # Graph attachment id.
name = "sample.txt"             # filename used by all four protocols.
content_type = "text/plain"
# size = 100                    # optional; defaults to the byte
                                # length of the file at data_path.
disposition = "attachment"      # optional; "attachment" (default) or
                                # "inline".
# cid = "sample-cid"            # optional; used when disposition =
                                # "inline" (without angle brackets;
                                # protocols add them on emit).
data_path = "blobs/sample.txt"  # required; resolved relative to the
                                # fixture file's parent dir. The bytes
                                # are loaded eagerly at startup and
                                # served verbatim from each protocol's
                                # download endpoint.
```

In Lua nest an `attachments` array on the email, as in
[jmap-attach.lua](../fixtures/jmap-attach.lua).
By default, give every attachment in the same account a distinct `blob_id`, even
across different emails and mailboxes. A JMAP download URL identifies
only the account and blob. A duplicate across emails prevents startup
or fails a scripted `email_create` with `blobIdConflict` if the id is
still in use when the step runs. [`duplicate_attachment_ids`](#server-quirks)
relaxes only this check between emails. Within a message the ids must
still be unique. Generated blob ids, attachments held in public folders
and the checks on public-folder restores remain protected.

Omit attachment `size` to report the actual byte count. A supplied size
does not change the file bytes. To test a link in the message instead,
use [`[[download]]`](downloads.md).

Use `graph_read_receipt_requested` in TOML or a Lua email table to
stage Graph's `isReadReceiptRequested` value on an existing message.
The field leaves the rendered MIME bytes unchanged.

`gmail_category` accepts one of `CATEGORY_PERSONAL`, `CATEGORY_SOCIAL`,
`CATEGORY_PROMOTIONS`, `CATEGORY_UPDATES`, and `CATEGORY_FORUMS`. Use
the same field and string values in Lua `email` and `email_create`
tables. Omit the field for a message without a category.

The optional `from` field also accepts an ordered array of addresses,
such as `from = ["alice@example.com", { name = "Bea", email = "bea@example.com" }]`.
Lua uses the same string, named table, or array-of-addresses forms.

### Generated blob ids

The mock generates blob ids from the email id: `blob-<id>` for the
whole message, `blob-<id>-text` / `blob-<id>-html` for the body
slots, and `blob-<id>-raw-body-<n>` / `blob-<id>-raw-attachment-<n>`
for the leaves of a raw MIME body (`<n>` a decimal index with no
leading zero). Each must name one email's bytes, so two rules hold
across the whole fixture.

- No email id is another email's id plus one of the suffixes `-text`,
  `-html`, `-raw-body-<n>` or `-raw-attachment-<n>`. With `e1` and
  `e1-html` both declared, `blob-e1-html` would be both `e1-html`'s
  whole message and `e1`'s HTML part.
- An authored attachment `blob_id` never spells a generated id of any
  email, its own included: `blob-e1`, `blob-e1-html` and the rest are
  refused while an email `e1` exists. `blob-001` above is fine unless
  an email `001` exists.

Both rules are syntactic: `e1-html` is refused even when `e1` stores
no HTML. A fixture breaking one fails to load, a change-script
`email_create` breaking one fails the step with kind
`blobIdConflict`, and the server skips conflicting `mock-email-<n>`
ids when assigning new ids. This includes ids that would conflict
with an email id or attachment in a future `email_create` step.
JMAP uploads also skip attachment ids declared in the script.

A [Graph draft content edit](protocols/graph.md#draft-content-identity)
reserves the old email id until `POST /test/fixture/reset`. A scripted
`email_create` using that id fails with `reservedId`. The two rules
above still apply to it and the server skips it when assigning new ids.

An EWS public item carrying a former mailbox message holds the original
attachment blob ids while it is in the public tree. Change-script email
creation and automatic id assignment both check those attachments.
A restore keeps the original attachment ids. It fails if one conflicts
with a generated id of a live or replaced email in any account, or if
a live attachment in the destination account uses the id for different
bytes.

### Body sources

For a structured email supply `body_text`, `body_html` or both.
For a complete message use [`body_path`](#parsed-rfc-822-messages).
For deliberately malformed bytes use [`body_raw_bytes`](#cross-protocol-raw-bytes-escape-hatch)
alongside a structured body. A structured message has the following MIME shape.

- `body_text` alone - a single `text/plain` part.
- `body_html` alone - a single `text/html` part.
- both - `multipart/alternative`, plain first, then HTML.
- with `[[email.attachment]]` entries, that body is the first child of
  `multipart/mixed`, each attachment a following part.

JMAP serves the plain part in `textBody` and the HTML part in
`htmlBody`; Gmail's payload is the same tree; Graph's single `body` is
the HTML when one is stored, else the text. The Lua `email({...})`
builder takes the same two keys. Multipart boundaries derive from the
content, never the email id ([IMAP message bodies](protocols/imap.md#message-bodies)).

### Parsed RFC 822 messages

Set `body_path` in TOML or Lua to load a complete UTF-8 `.eml` file,
resolved relative to the fixture. Supply the email id, mailbox ids
and received timestamp as usual. The file supplies message headers,
the text and HTML bodies, and attachments. Omit `body_text`,
`body_html`, `body_raw_bytes`, `has_attachment` and authored
attachments when using `body_path`. The parsed headers take precedence
over authored addresses, subject and message ids. You can still set
`graph_read_receipt_requested` to control Graph's `isReadReceiptRequested`
without changing the file bytes. See [body-raw.toml](../fixtures/body-raw.toml).

```toml
[[email]]
id = "example-eml"
mailbox_ids = ["mbx-inbox"]
received_at = "2026-01-15T10:00:00Z"
body_path = "body-raw.eml"
```

JMAP `Email/import`, Gmail `messages.send`, Graph raw-MIME create,
IMAP APPEND and `POST /test/email` use the same projection. The
From and To fields retain all mailbox entries in header order. The
parsed Date supplies the sent timestamp when valid, with the received
timestamp as fallback. For fixture mail an explicit `sent_at` controls
the structured timestamp. Whole-message reads use the stored RFC 822
block. IMAP part reads use the original transfer encoding and
boundaries. Gmail and JMAP expose the parsed tree and Graph exposes its
attachments and preferred HTML or plain text body. Attachment downloads
serve the transfer-decoded bytes, including binary data carried in
base64. Whole-message reads preserve delivery octets even when the
message is not UTF-8. Authored `body_path` files still require UTF-8,
so use transfer encodings for binary content in fixture files.

### Cross-protocol raw-bytes escape hatch

Supply `body_raw_bytes` as a string containing the complete message,
including headers. The server does not parse its MIME structure.
Use this to test clients handling broken messages.

- IMAP reads the whole message, headers and text from the raw block.
  `BODY[1]` returns the body and `BODY[1.MIME]` returns the header block.
  Without a blank line the entire block counts as headers. Other numbered
  paths return `NIL`. `BODYSTRUCTURE` reports one `text/plain` leaf of
  the full raw size. See
  [IMAP message bodies](protocols/imap.md#message-bodies).
- JMAP: `bodyValues` carries the raw bytes lossily decoded as UTF-8
  (JSON cannot carry arbitrary bytes). See
  [JMAP](protocols/jmap.md).
- Gmail: `payload.body.data` carries the raw bytes base64url-encoded
  with no `parts[]`; headers stay structured. See
  [Gmail](protocols/gmail.md).
- Graph: `$value` returns the raw bytes; the JSON message projection
  still reads the structured fields. See
  [Graph](protocols/graph.md).

```toml
[[email]]
id = "broken-mp"
mailbox_ids = ["mbx-inbox"]
received_at = "2026-01-15T10:00:00Z"
from = "alice@example.com"
to = ["test@example.com"]
subject = "malformed"
body_text = "ignored on the IMAP wire"
body_raw_bytes = """\
From: alice@example.com\r
Subject: malformed\r
Content-Type: multipart/mixed; boundary="X"\r
\r
--X-but-no-real-boundary\r
broken body\r
"""
```

Keep a structured body, even a placeholder. Omit attachments.
Structured fields such as `subject` can intentionally disagree with
the raw message. JMAP `header:*` and `sender`, Graph
`internetMessageHeaders` and IMAP `BODY[HEADER]` read the raw headers.
For example, a missing raw Message-ID stays missing in those views
even if you set `message_id`. Use this to supply headers such as
Authentication-Results, List-Unsubscribe or Sender. Message size
reflects the raw bytes.

### Message reactions (Graph extended properties)

Two optional per-email fields stage Exchange reaction state:

```toml
[[email]]
id = "email-liked"
mailbox_ids = ["mbx-inbox"]
received_at = "2026-01-15T10:00:00Z"
body_text = "Good news"
reaction_type = "like"   # optional; the signed-in user's own reaction
reaction_count = 3       # optional; total reactions across all reactors
```

They project onto the Microsoft Graph
`singleValueExtendedProperties` read as the two GUID-qualified named
properties real Graph uses:

| Fixture field    | Graph property id                                              |
|------------------|----------------------------------------------------------------|
| `reaction_type`  | `String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name OwnerReactionType`   |
| `reaction_count` | `Integer {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name ReactionsCount`     |

Omit either or both fields to leave those properties off the wire.
For example, set only `reaction_count` for a message that other users
reacted to. Supply a nonnegative count and a nonempty type.

Only the Graph surface projects these. JMAP / IMAP / Gmail have no
equivalent property, so they ignore the fields.

Reactions are mutable mid-run through the `email_reaction`
change-script op; see the change-script section below.

### Threading

The default `thread_id` is the email's own `id`. Give related messages
the same nonempty `thread_id` in the fixture and in scripted creates.
Reply headers alone do not group authored messages.

For deliveries at run time the server can join a reply to an existing
thread using its headers and subject. This applies to JMAP creates and
imports, Graph draft creation, IMAP APPEND, SMTP Sent filing and
`POST /test/email` without an explicit `thread_id`. See [JMAP](protocols/jmap.md)
for matching rules. Gmail `messages.send` uses the client's explicit
`threadId` to join a thread.

### Timestamps

Quote timestamps in both formats, including `start_at` for bulk
mail. An absolute timestamp is a strict RFC 3339
`date-time`: `YYYY-MM-DDTHH:MM:SS`, an optional `.` plus one or more
fraction digits, then `Z` or `+HH:MM` / `-HH:MM` (`T` and `Z` may be
lowercase). Invalid timestamps fail when read, including a space separator, a
missing seconds or minutes field, a comma fraction, ISO basic forms,
RFC 9557 `[...]` annotations, a missing offset, and a leap second
(`:60`). Sub-second precision is dropped (truncated), so every authored
instant is a whole second. Recurrence fields have additional
[whole-second requirements](#calendars-and-events-optional). Instants are stored as UTC and every
protocol wire renders them in its own form (RFC 3339 `Z` strings,
Gmail `internalDate` milliseconds, RFC 2822 `Date:` headers). The request log and the
SMTP submission log carry a wall-clock `received_at` (see
[request log](request-log.md)).

Relative form: anywhere an authored timestamp goes, the string may
instead be `start`, or `start` followed by `-` / `+` and one or more
`<digits><unit>` terms, units `w` (7 days), `d` (24 hours), `h`, `m`,
`s`, each at most once and in that order: `start-2d3h` is two days and
three hours before the time anchor. It resolves once, at load (or, for
a change script / `POST /test/email`, when read), against the
process-wide anchor: `--time-anchor <RFC 3339|now>` when given, else
the process startup time in whole seconds. A reset rewinds to the values
resolved at load; it does not re-resolve. A fixture that uses the
relative form is byte-stable only under a fixed `--time-anchor`; one
that uses only absolute timestamps is unaffected by the anchor.

Client writes have protocol-specific timestamp rules. They can retain
fractions that are visible on `GET /test/snapshot-state` even when a
particular wire format displays only seconds.

### Address shape

Email addresses in message headers have two forms.

- A bare string `"alice@example.com"` - interpreted as
  `{name: null, email: "alice@example.com"}`.
- A table `{name = "Alice", email = "alice@example.com"}`.

For contact email tables use `address` in place of `email`.

## Calendars and events (optional)

```toml
[[calendar]]
id = "cal-work"
name = "Work"
color = "lightBlue"        # optional; passed through to Graph
is_default = true          # optional; defaults to false
                           # at most one marked default per account
access_role = "writer"     # optional; the account's Google Calendar
                           # accessRole on this calendar: owner
                           # (default), writer, reader or
                           # freeBusyReader. Projected by every
                           # calendar listener (gcal accessRole, Graph
                           # canEdit, the CalDAV privilege set, JMAP
                           # myRights), and every one refuses event
                           # writes on reader / freeBusyReader; only
                           # the owner may delete the calendar. Reads
                           # are not gated.
time_zone = "Asia/Tokyo"   # optional IANA id (else a load error); UTC
                           # when unset. Served as gcal calendarList
                           # and JMAP Calendar `timeZone`; the zone
                           # whose midnights place an all-day date on
                           # Google range reads, on CalDAV REPORTs
                           # naming no C:timezone, and on Graph ones
                           # for an all-day event naming no zone of
                           # its own. Not served as CalDAV
                           # calendar-timezone (only a MKCALENDAR-
                           # submitted value is).

[[event]]
id = "ev-001"
calendar_id = "cal-work"   # required; must reference a declared calendar
subject = "Standup"
body_preview = "Daily ..." # optional
body_text = "..."          # optional
start = "2026-01-15T09:00:00Z"   # required, RFC3339
end   = "2026-01-15T09:15:00Z"   # RFC3339; exactly one of `end` and
                                 # `duration`
# duration = "PT15M"             # the end as an RFC 5545 duration,
                                 # kept as written: whole days are
                                 # nominal (added to each occurrence's
                                 # wall clock in the event's zone), so a
                                 # P1D series lasts 23 hours across a
                                 # spring-forward. CalDAV serves it as
                                 # DURATION, JMAP as `duration`. With
                                 # `end`, every occurrence lasts the
                                 # exact first span.
location = "Conf Room A"   # optional
status = "confirmed"       # optional; confirmed, tentative or cancelled
availability = "busy"      # optional; free, tentative, busy, out_of_office,
                           # working_elsewhere or unknown
privacy = "public"         # optional; public, private, secret or personal
organizer = { name = "Alice", email = "alice@example.com" }
attendees = [
    { name = "Bob", email = "bob@example.com", status = "accepted" },
    { uri = "urn:uuid:room", kind = "location", roles = ["optional"] },
    "carol@example.com",
]
is_all_day = false         # optional
recurrence_rule = "FREQ=WEEKLY;BYDAY=MO,TH,FR;COUNT=10"   # optional;
                                                          # raw RFC 5545
                                                          # RRULE value
                                                          # without the
                                                          # "RRULE:" prefix
recurrence_exdates = [
    "2026-01-19T09:00:00Z",
    "2026-01-22T09:00:00Z",
]                                                         # optional;
                                                          # excluded
                                                          # recurrence
                                                          # instances
recurrence_rdates = [
    "2026-03-18T17:00:00Z",
]                                                         # optional;
                                                          # RDATE extra
                                                          # instances
```

`recurrence_rdates` takes the form `recurrence_exdates` does (an
RFC 3339 instant; a UTC midnight label on an all-day event). The series
is the start, the rule's instances and every inclusion; `COUNT` and
`UNTIL` bound the rule alone, an exclusion removes an inclusion too, and
an event with inclusions and no rule is a series. An inclusion must name
a whole second, lie at or after `start`, and on a zoned event not fall
on a fold's second side; an exclusion needs a rule or an inclusion. Each
is a load error otherwise. The Lua `event({...})` builder takes the same
key.

An `UNTIL` keeps the value kind it is written in (DATE `YYYYMMDD`,
floating `YYYYMMDDTHHMMSS`, or UTC with `Z`); a DATE or floating bound
is read in the event's zone. The iCalendar projections lower it to the
kind beside the start they emit (see
[CalDAV](protocols/caldav.md)).

Each calendar listener projects the rule, inclusions and exclusions in
its own shape and parses them back on writes; see the CalDAV, Google
Calendar, Graph and JMAP surface docs. The same recurrence rules apply to range reads (Google `singleEvents`, Graph
`calendarView`, the JMAP query and CalDAV time-range matches). The server rejects a sub-daily `FREQ`, `RSCALE`, an
extension part, `COUNT` with `UNTIL`, an `UNTIL` of another value kind
than the start (a DATE for all-day, UTC or floating for timed) or a combination forbidden by RFC 5545. An event id shaped
`{x}_{YYYYMMDD}`, `{x}_{YYYYMMDDTHHMMSSZ}` or `{x}_{YYYYMMDDTHHMMSS}`
(a floating series' civil slot) is reserved for recurrence
instance ids and is refused the same way. A recurring event's `start`
and every `recurrence_exdates` and `recurrence_rdates` entry must name
a whole second: a
fraction is refused before the authored parser would drop it (which
would silently exclude a different, whole-second occurrence).

### Calendar range queries

Add these fields to existing calendar and event tables to test time windows (Google `events.list` timeMin/timeMax,
Graph `calendarView`, JMAP `CalendarEvent/query`, CalDAV
`calendar-query` REPORT):

```toml
[[calendar]]
caldav_empty_report = true   # optional; the CalDAV calendar-query
                             # REPORT returns an empty-but-successful
                             # 207 multistatus regardless of the
                             # events the calendar holds (exercises a
                             # consumer's empty-pull deletion guard).
                             # Such a calendar advertises no RFC 6578
                             # sync-token, so the consumer stays on
                             # the snapshot path the guard lives on.

[[event]]
time_zone = "Europe/Oslo"    # optional; the zone a timed event is
                             # anchored to. Its `start` / `end` are
                             # AUTHORED as that zone's wall clock: the
                             # UTC clock digits of the written value
                             # ("2026-06-02T09:00:00Z" = 09:00 Oslo,
                             # 07:00Z), converted once at load (and at
                             # apply time for a change-script
                             # event_update, in the live event's zone).
                             # A wall clock inside a DST gap is a load
                             # / step error. Projections: CalDAV
                             # DTSTART;TZID=<zone>:<local>, JMAP a bare
                             # `start` + `timeZone`, Graph UTC times +
                             # originalStartTimeZone / recurrence
                             # recurrenceTimeZone, Google UTC dateTime +
                             # `timeZone`. Must be a known IANA id, else
                             # a load error. On an all-day event it is
                             # the zone Graph range reads place its
                             # dates in (`UTC` kept explicit), as a
                             # Graph all-day write records; unset, the
                             # calendar's `time_zone` applies.
reminders = [                # optional; VALARM (CalDAV) + JSCalendar
                             # `alerts` (JMAP). Graph / Google omit.
    { trigger = "-PT15M" },                       # relative-to-start
    # Relative to the end, with explicit email delivery fields.
    { trigger = "-PT5M", related_end = true, action = "EMAIL", email = { recipients = ["me@example.test"], subject = "Reminder", body = "Check the agenda" } },
    { trigger = "20260602T133000Z", absolute = true }, # absolute (iCal UTC)
]
raw_ical = """..."""         # optional; verbatim iCalendar body served
                             # by CalDAV GET / REPORT instead of the
                             # structured projection. Stages a
                             # multi-VEVENT resource (master +
                             # RECURRENCE-ID overrides + STATUS:CANCELLED
                             # in one .ics) or a deliberately malformed
                             # body to test per-resource parse failures. The calendar-query
                             # time-range reads a readable body's own
                             # VEVENTs (master + RECURRENCE-ID
                             # overrides); a malformed body, or one
                             # using a construct the evaluator does not
                             # model, falls back to the structured
                             # start / end / rule (see
                             # docs/protocols/caldav.md).
                             # Graph / JMAP / Google ignore it.
```

A CalDAV PUT replaces `raw_ical` with the structured event. It keeps
unmodelled properties as CalDAV-only lines unless you enable
[`quirks.caldav.drop_unmodelled_properties`](#caldav-quirks). See
[What a PUT stores](protocols/caldav.md#what-a-put-stores).

An EMAIL reminder may include an `email` table with `recipients` (a
nonempty array of bare mailbox addresses), `subject`, and `body`.
This table is available in TOML and Lua, including occurrence edits.
Subject and body are iCalendar TEXT. Tabs and line breaks are accepted,
and other ASCII control characters are refused. Without the table,
CalDAV uses the calendar owner's address and `Reminder` for both text
fields. JMAP projects the trigger and action.

All-day events emit a `VALUE=DATE` DTSTART/DTEND on CalDAV (not a
bare `X-MICROSOFT-CDO-ALLDAYEVENT` hint) with an exclusive end
date (author `end` as the day *after* the last covered day, e.g. a
one-day event on 2026-06-02 uses `end = "2026-06-03T00:00:00Z"`),
matching the uniform exclusive all-day end contract.

The Google `events.list` no-token path honours `timeMin` /
`timeMax` (half-open overlap) and `orderBy=startTime`, and a
per-event GET (`.../events/{id}`) serves the event-detail read.
`fixtures/calendar-pull-small.toml` is a worked example covering every
affordance above (Graph `calendarView` bounds are in the Graph surface
doc).

Validation rules:

- `calendar.id` is unique within the fixture, and is not `outbox`
  while CalDAV scheduling is enabled (see "CalDAV server
  capabilities").
- Each account can have zero or one calendar with `is_default = true`.
  Both TOML and Lua resolve an omitted calendar `account_id` to the
  primary account before checking uniqueness. CalDAV creates unmarked
  calendars, including when recreating a deleted default. Fixture
  reset restores the authored defaults.
- `event.id` is unique within the fixture.
- `event.calendar_id` must reference a declared calendar.
- `event.start` and `event.end` are RFC3339; sub-second precision is
  dropped (and refused on a recurring start).
- Exactly one of `event.end` and `event.duration`; an all-day duration
  is whole days. An all-day event spans whole days from a date label.
- `event.recurrence_exdates` entries are RFC3339 timestamps naming the
  excluded occurrence's start INSTANT (not a zone wall clock), on a
  whole second.
- `calendar.time_zone` is a known IANA id.

A change-script `event_create` takes the same keys (`duration`
included) and passes the same checks; an `event_update` is judged on
the record it leaves behind, a `start` there moving the end along with
a written duration and an `end` replacing it.

An event's organizer and attendees use the same participant format.
Use a bare mailbox or a table with exactly one of `email` (decoded
mailbox) and `uri` (absolute calendar URI). Optional fields are
`name`, `status`, `roles`, `kind` and `expect_reply`. Status defaults
to `accepted` for an organizer and `needs-action` for an attendee.
The other responses are `declined`, `tentative` and `delegated`.
Kind is one of `individual`, `group`, `resource` or `location`. A
non-organizer `roles` list must not be empty.
Roles can include `attendee`, `optional`, `informational`, `chair`,
`contact` or `resource`. The organizer declaration confers the owner
role independently of attendance. CalDAV and JMAP serve URI-only
participants. Graph and Google omit them from the wire projection.

An omitted event status stays absent on CalDAV and reads as confirmed
on JMAP and Google. A cancelled event remains in the fixture and
keeps its identity. A change-script `event_update` can change `status`.
Availability and privacy stage protocol metadata without changing
calendar access control. Alert triggers must be whole-second durations
or absolute basic UTC date-times, with signed offsets accepted.
JMAP projects only display and email alarms with valid triggers.

Use `occurrence_edits` to author a list of edits on a recurring event.
The example below assumes `ev-001` above without an event `time_zone`.
Each `slot` is an RFC 3339 timestamp naming the generated start instant
(or UTC midnight of the original date for an all-day slot). Duplicate,
excluded and nonexistent slots are refused.

```toml
[[event.occurrence_edits]]
slot = "2026-01-16T09:00:00Z"
subject = "Off-site"
clear_location = true
```

An edit can assign `start`, `end` or `duration` for the end, `subject`,
`body_text`, `location`, `status`, `attendees` and `reminders`. Written times use
the event's authored time convention. Unassigned fields inherit from
the series, including the end rule for a moved start. Use
`clear_body_text = true` or `clear_location = true` to keep a field
empty even when the master has a value. Empty attendee and reminder
arrays explicitly replace those lists.

Lua's `calendar({...})` and `event({...})` builders accept the same
fields. For example, an event can declare
`occurrence_edits = { { slot = "2026-01-16T09:00:00Z", clear_location = true } }`.
In TOML and Lua, `event_create` accepts the same list and
`event_update` can replace it after applying the series patch. Omit
the list to keep surviving edits, or supply an empty list to clear
all edits. Exclusions are separate.

Every calendar listener (Graph, Google, JMAP, CalDAV) projects the same
`Calendar` / `Event` records, and a write through one surfaces in the
others' change feeds. Wire shapes are in the per-protocol surface docs.

## Contact folders and contacts (optional)

```toml
[[contact_folder]]
id = "cf-default"
display_name = "Contacts"
is_default = true             # optional; at most one default per account
# parent_folder_id = "cf-root"  # optional; must reference a declared folder

[[contact]]
id = "contact-001"
created_at = "2025-12-01T10:00:00Z" # optional authored timestamp
updated_at = "2025-12-02T10:00:00Z" # optional authored timestamp
folder_id = "cf-default"      # required; must reference a declared folder
display_name = "Alice Anderson"  # optional
emails = [
    # name: per-address display name (Graph emailAddress.name).
    # label: type label (People type, JSContact contexts / label,
    #   vCard TYPE); Graph cannot carry it.
    # primary: the preferred address (People sourcePrimary, JSContact
    #   pref 1, vCard TYPE=PREF); at most one per list.
    { name = "Alice", address = "alice@example.com", label = "work", primary = true },
    "alice.anderson@example.org",  # bare-string sugar - no name, label
                                   # or preference
]
# Enriched columns (all optional). These thread through EVERY provider
# projection (JMAP JSContact, Graph Outlook contact, People Person,
# CardDAV vCard) and each provider's write-back, so a written value
# round-trips on the next read. A part one provider's wire cannot
# express is kept across that provider's writes (matched by identity:
# address, number, structured address) rather than dropped.
phones = [
    { number = "+15551234", kind = "mobile", primary = true },  # kind: mobile/home/work/...
    "+15559999",                                # bare-string sugar (no kind)
]
# Organizations, in order. Graph serves only the first (companyName /
# jobTitle / department); department rides the vCard ORG unit
# component and has no JSContact slot.
organizations = [
    { name = "Analytical Engines", title = "Programmer", department = "R&D" },
    { title = "Volunteer" },     # a title-only organization
]
# Or, for one organization, the sugar (not together with organizations):
# company = "Analytical Engines"
# job_title = "Programmer"
# department = "R&D"
addresses = [
    # street: every street line, newline-joined. formatted: display
    # text (People formattedValue, JSContact full); vCard and Graph
    # carry none, so their writes keep it only while the structured
    # parts are unchanged. Graph maps label home / work (or business) /
    # other (or none) to homeAddress / businessAddress / otherAddress.
    { label = "home", street = "1 Example St\nUnit 2", locality = "Springfield", region = "IL", postal_code = "62701", country = "US", primary = true },
]
# A picture: a URI, or standard-base64 bytes with their media type. A
# base64 data: URI is read as inline bytes. People serves inline bytes
# as a data: URI photo url; Graph serves inline bytes at
# contacts/{id}/photo/$value and nothing for a URI.
photo = { data = "iVBORw0KGgo=", media_type = "image/png" }
# photo = { uri = "https://example.test/alice.jpg" }
notes = "auto-collected note"
groups = ["contactGroups/friends"]  # Google contactGroup membership
malformed_vcard = false      # when true, the CardDAV mock serves an
                             # unparseable vCard body for this contact
                             # (a client that skips one bad card and keeps the page)
```

Validation:

- `contact_folder.id` is unique across folders.
- Each account may have at most one folder with `is_default = true`.
- `contact_folder.parent_folder_id`, if present, references a
  previously declared folder in the same account.
- `contact.id` is unique across contacts.
- `contact.folder_id` references a declared folder.
- At most one email, one phone and one address of a contact is
  `primary` (the same rule every provider write is held to).
- `organizations` and the `company` / `job_title` / `department`
  sugar are not given together.
- `photo` is either `uri`, or `data` (non-empty standard base64) with
  `media_type`. Inline media types must be two HTTP tokens separated
  by a slash, without parameters, and are stored in ASCII lowercase.
  The `data:` scheme and `;base64` marker are case-insensitive. The
  media type is percent-decoded on input and escaped as needed when
  served in a URI. A base64 `data:` URI must decode to non-empty bytes.
  An omitted type uses the mock default `application/octet-stream`.

The change-script `contact_create` takes the same keys, and
`contact_update` takes each as a full replacement (`emails`, `phones`,
`organizations`, `addresses`, `photo`, plus `clear_photo = true`); its
`company` / `job_title` / `department` set the first organization's
fields, creating it when the contact has none. The date keys use the
same authored timestamp syntax as email and event dates. A
`contact_update` can set `updated_at` or clear it with
`clear_updated_at = true`. When it omits the date or repeats the previous
instant, a content edit clears the date. Creation dates are preserved
by `contact_update`. These rules also apply to Lua.

Contacts and folders project over the Graph
`/v1.0/me/contactFolders/...` + `/v1.0/me/contacts/...`, the JMAP
`AddressBook/*` + `ContactCard/*`, the Google People
`/v1/people/me/connections`, and the CardDAV `/addressbooks/...`
surfaces from one canonical type. Each contact-folder is also a
CardDAV address book. Reads and change-log deltas cross all four
providers; a write on any one surfaces on the others.

The Lua loader exposes the same blocks via `contact_folder({...})`
and `contact({...})` builders; `emails` and `phones` accept the same
bare-string-or-table sugar as the TOML form.

### Google-only contact surfaces (optional)

Use `contact_group` and `other_contact` for People. The directory
rows in this section also serve CardDAV.

```toml
# Contact groups - GET /v1/contactGroups
[[contact_group]]
id = "contactGroups/friends"   # People resource name
name = "Friends"

# otherContacts - auto-collected addresses; GET /v1/otherContacts.
[[other_contact]]
id = "otherContacts/oc1"       # People resource name
display_name = "Auto Collected"  # optional
emails = ["auto@example.test"]
phones = [{ number = "+15550000", kind = "work" }]  # optional

# Account directory (GAL) people, shared by People and CardDAV.
# [[account]] directory = true permits lookup even with no rows.
# false refuses lookup, and declaring rows with false is a load error.
# With the key absent, the account can look up its directory if it
# has any directory_person rows.
[[directory_person]]
id = "people/dir1"             # People resource name
display_name = "Directory Person"
emails = ["dir@corp.test"]
phones = [{ number = "+15551111", kind = "work" }]
company = "Corp"               # or organizations = [ ... ] as on contact
job_title = "Engineer"
department = "Platform"
```

All three carry an optional `account_id` (defaults to primary).
Lua builders: `contact_group({...})`, `other_contact({...})`,
`directory_person({...})`.

People refuses unavailable directories with 403. CardDAV advertises
the gateway only when the requesting account has directory access.
Both apply the permission before filtering, so a permitted search
with no matches succeeds with an empty result. Graph derives its
directory from the declared accounts.

## Master categories (optional)

```toml
[[category]]
id = "cat-work"
display_name = "Work"
color = "preset0"           # optional; Graph preset enum string

[[category]]
id = "cat-personal"
display_name = "Personal"   # color absent -> field omitted on wire
```

Validation:

- `category.id` is unique across categories.
- The mock accepts `color` strings outside the Graph preset values
  (`preset0` through `preset24` or `none`).

Categories project flat over the Graph
`/v1.0/me/outlook/masterCategories` surface (no folder scope -
they're per-account in real Graph). The Lua loader exposes the same block via
`category({...})`.

## Sending identities (optional)

```toml
[[send_as]]
account_id = "account-1"           # optional, defaults to the primary account
send_as_email = "alias@example.com"
id = "identity-alias"              # optional JMAP Identity id
display_name = "Alias"             # Gmail displayName, JMAP name
reply_to_address = "desk@example.com"   # or the full JMAP list:
# reply_to = ["desk@example.com", { name = "Desk", email = "d2@example.com" }]
signature = "<p>HTML</p>"          # Gmail signature, JMAP htmlSignature
text_signature = "-- plain"        # JMAP textSignature (no Gmail slot)
is_default = true                  # Gmail isDefault
treat_as_alias = true              # Gmail treatAsAlias (default true)
is_primary = false                 # true only on the account's own address
```

One table for an account's sending identities, projected by Gmail
`settings/sendAs` and JMAP `Identity`. Every account has its own
address (`[[account]] name`) as its primary identity: if no row is
that address, the loader appends one (no name, no signatures) after
the authored rows, in account order. So the identity list is never
empty.

As in [JMAP submission](protocols/jmap.md), a row is the
account's own address when it is concretely the same mailbox - domain
compared ASCII case-insensitively, local part exactly once a
quoted-string is unquoted. So for account `sales@example.com` the rows
`"sales"@example.com` and `sales@EXAMPLE.com` are its own address,
while `Sales@example.com` is another mailbox (an alias, and the
primary is still appended), and a wildcard `*@example.com` never is,
even for account `"*"@example.com`.

Validation:

- `(account_id, send_as_email)` is unique by exact spelling: the
  spelling is the Gmail `sendAs/{email}` resource key. Rows that only
  name the same mailbox (`sales@x`, `"sales"@x`) may coexist, which
  stages several personas of one address.
- `reply_to_address` and `reply_to` are mutually exclusive. Gmail
  shows the first reply-to address only.
- An empty string in `display_name` / `signature` / `text_signature`
  is the same as leaving it out.
- `[[account]] name` must be a concrete mailbox (see `[[account]]`):
  it is the account's primary identity, which must be a From address
  of its own; a wildcard is a pattern, not an address, and a string
  that is no mailbox permits nothing.
- The primary is the own-address row: with one, that row (`is_primary
  = false` on it is an error); with several, exactly one must say
  `is_primary = true` (the others may say `false` or nothing); with
  none, the appended row. `is_primary = true` on any other row is an
  error.
- A row whose address is no mailbox is accepted and permits nothing
  (a JMAP submission naming it is `forbiddenFrom`). A client may refuse to
  pick a default identity from a listing holding a row it cannot read,
  so such a row is a negative fixture for that path.
- At most one `is_default = true` per account; with none, the primary
  is the default.
- `id` defaults to `identity-<account_id>-<send_as_email>` with every
  character outside `A-Za-z0-9_-` mapped to `_`. An authored `id` must
  use only those characters. Every id is at most 255 octets and unique
  across the fixture; on a derived-id collision or overflow set `id`
  explicitly.

The Lua loader exposes the same block via `send_as({...})`.

## Groups (optional)

Cross-account groups for the Microsoft Graph `/v1.0/groups/...`
surface. Each group names a `members` list of declared
`[[account]]` ids; the same account can belong to several groups.

```toml
[[group]]
id = "grp-eng"
display_name = "Engineering"
description = "Engineering team"   # optional
mail = "engineering@example.com"   # optional
mail_enabled = true                # optional; defaults to false
security_enabled = true            # optional; defaults to false
group_types = ["Unified"]          # optional; defaults to []
members = ["account-1"]
```

Validation:

- `group.id` is unique across groups.
- Every entry in `members` must match a declared
  `[[account]]` id.
- Member ids must be unique within one group.

Groups project over the Graph
`/v1.0/groups`, `/v1.0/groups/{id}`,
`/v1.0/groups/{id}/members`, `/v1.0/me/memberOf`, and
`/v1.0/users/{id}/memberOf` surfaces. The Lua loader exposes the
same shape via `group({...})`.

Change scripts can mutate this read surface without advancing an account
mail delta: `group_create` accepts the full shape above, `group_update`
accepts `{ id, display_name?, mail?, group_types?, members? }` (arrays are
full replacements, so `[]` in TOML or `{}` in Lua clears them), and `group_destroy` is an array of ids.
Group members are validated against declared accounts at apply time. In
TOML and Lua, omit `mail` to keep it, give a string to replace it, or set
`mail = false` to clear it.

## Shared-folder ACLs (optional)

RFC 4314 access-control grants for the IMAP other-users namespace.
Each `[[acl]]` shares an owned mailbox with another declared
account, exposing it under that account's `#user/<owner>/...`
namespace. A top-level table, separate from `[[mailbox]]`.

```toml
[[acl]]
mailbox_id = "mbx-bob-inbox"   # an owned mailbox
identifier = "account-alice"   # the account it is shared with
rights = "lr"                  # optional; RFC 4314 rights, default "lr"
```

Validation:

- `mailbox_id` must match a declared `[[mailbox]]`.
- `identifier` must match a declared `[[account]]`.
- `identifier` must not be the mailbox's own account (the owner
  holds full `lrswipkxtea` rights implicitly).
- When supplied, `rights` must be non-empty and contain only
  `lrswipkxtea`, the RFC 4314 rights implemented by the mock.
  Omission defaults to `lr`. The same rule applies to change-script
  `acl_grant` entries at load time.
- `(mailbox_id, identifier)` pairs are unique.

The granted `rights` are honoured letter by letter by IMAP (listing,
opening, and per-command write gates); the mapping is in
[IMAP shared folders](protocols/imap.md). So
`rights = "lr"` is a read-only shared folder and
`rights = "lrswipkxte"` a writable one. Fixtures:
`fixtures/shared-rights.toml` (both in one fixture),
`fixtures/imap-shared-copy.toml`, `fixtures/imap-rights.toml`. The Lua
loader exposes the same shape via `acl({...})`. Grants are also mutable
mid-run through the change script's `acl_grant` / `acl_revoke` ops (see
"Incremental change scripts"); `fixtures/imap-acl-lifecycle.toml`
stages a mid-session grant and revoke.

## EWS public folders (optional)

Org-wide public-folder tree for the EWS `FindFolder` / `FindItem` /
`GetItem` surface. Not account-scoped: folders hang off a synthetic
`publicfoldersroot`. `[[public_folder]]` declares the tree,
`[[public_item]]` the messages inside it.

```toml
[[public_folder]]
id = "pf-root-eng"
display_name = "Engineering"
# parent_id omitted -> top-level (child of publicfoldersroot)
# folder_class omitted -> "IPF.Note" (a mail folder)
# effective_rights omitted -> read-only (Read alone)

[[public_folder]]
id = "pf-eng-releases"
display_name = "Releases"
parent_id = "pf-root-eng"

# A non-mail public folder plus a writable one.
[[public_folder]]
id = "pf-team-calendar"
display_name = "Team Calendar"
folder_class = "IPF.Appointment"

[[public_folder]]
id = "pf-drafts"
display_name = "Team Drafts"
effective_rights = { read = true, create_contents = true, modify = true, delete = true }

[[public_item]]
id = "pi-eng-001"
folder_id = "pf-root-eng"
subject = "Team sync notes"
from = "lead@example.com"       # bare string or { name, email }
to = ["team@example.com"]       # optional
body_text = "Notes from the weekly sync."   # optional
body_html = "<p>Notes.</p>"     # optional; wins over body_text on GetItem
received_at = "2026-02-01T09:00:00Z"
# created_at = "2026-02-01T08:55:00Z" # optional, independent of received_at
# article_number = 24                    # optional EWS integer property 0x0E23
is_read = false                 # optional; EWS IsRead, default false
flagged = false                 # optional; EWS Flag, default false
categories = ["Blue"]           # optional; EWS Categories, default empty

# Optional; same shape as `[[email.attachment]]`.
[[public_item.attachment]]
blob_id = "pf-blob-001"
name = "sync-notes.txt"
content_type = "text/plain"
disposition = "attachment"      # optional; "attachment" | "inline"
data_path = "blobs/sample.txt"  # relative to the fixture file
```

`effective_rights` accepts any subset of `create_associated`,
`create_contents`, `create_hierarchy`, `delete`, `modify`, `read`,
`view_private_items`; omitted bits default to the read-only shape
(`read = true`, everything else false).
Set `read = false` to stage an EWS `ErrorAccessDenied` on public
item listing and hydration, including attachment bytes. Folder
discovery still reports the folder and its effective rights. The other
rights bits independently control the corresponding item writes.

Validation:

- `public_folder.id` / `public_item.id` are each unique within their
  table, and neither may start `ews.`: that prefix is the EWS handle of
  a mailbox message or folder (a `MoveItem` resolves ids against both
  stores), so a public id of that shape could be made ambiguous by an
  unrelated mailbox record.
- `public_folder.parent_id` (when present) must reference another
  declared public folder, and a folder cannot parent itself.
- `public_folder.folder_class`, when given, must be non-empty.
- `public_item.folder_id` must reference a declared public folder.
- Provide `public_item.received_at`, `public_item.created_at`, or both,
  using [fixture timestamp syntax](#timestamps). An omitted timestamp
  stays absent. Use only `created_at` for an item the EWS mail walker
  finds in its unreceived segment.
- `public_item.article_number` is an optional signed 32-bit integer.
  Omitting it stages an unnumbered item. Explicit duplicates are allowed.
- Public attachment `blob_id`s are unique across the *whole* public
  tree, not just within their item: EWS `GetAttachment` resolves an
  attachment by id alone, with no item context.
- A public attachment's `data_path` must exist and be readable.

Lua authoring: `public_folder({ id, display_name, parent_id?,
folder_class?, effective_rights? = { ... } })` and `public_item({ id,
folder_id, subject, from, to?, body_text?, body_html?, attachments?,
received_at?, created_at?, article_number?, is_read?, flagged?,
categories? })`, the same fields with
the `email` builder's address and attachment shapes; both feed the
same validation. See [TOML](../fixtures/ews-public-writes.toml) and [Lua](../fixtures/ews-public-writes.lua) examples.

The tables are the authored baseline: EWS `UpdateItem` / `DeleteItem` /
`MoveItem` edit `is_read` / `flagged` / `categories`, retire items and
mint moved ids at runtime, with `effective_rights` enforced, and
`POST /test/fixture/reset` rewinds them. An authored id may take any
form but the reserved `ews.` prefix, including the `pubitem-N` shape
moves mint; allocation skips every id already present. A `MoveItem`
between a public folder and a mailbox converts a message between the
two stores at runtime. Public-to-public moves carry the staged times
and article number. Moving a creation-only item into a mailbox uses its
creation time for the mailbox timestamps. A move from a mailbox into
a public folder supplies its mailbox receipt time, with creation time
and article number absent. See [EWS](protocols/ews.md).

### Autodiscover redirects (optional)

Staged EWS Autodiscover redirect answers. A row answers a settings
request with a redirect instead of settings, so chains, loops and
cross-origin targets can be staged. Served on both EWS mounts.

```toml
# Asked for this address at a canonical Autodiscover path: re-ask for
# another address.
[[autodiscover_redirect]]
mailbox = "replica@example.com"
redirect_address = "replica@tenant.example.com"

# Asked for this address (canonical paths): re-ask at another endpoint,
# which is then served and answers settings.
[[autodiscover_redirect]]
mailbox = "replica@tenant.example.com"
redirect_url = "/autodiscover/tenant/autodiscover.svc"

# Only at this endpoint (beats a row without `endpoint`), with an
# absolute URL emitted verbatim and never served (a negative test).
[[autodiscover_redirect]]
mailbox = "x@example.com"
endpoint = "/autodiscover/tenant/autodiscover.svc"
redirect_url = "https://elsewhere.example/autodiscover/autodiscover.svc"
```

- `mailbox` is non-empty and matched case-insensitively; exactly one of
  `redirect_address` / `redirect_url` is set.
- `endpoint` and a path-relative `redirect_url` must start
  `/autodiscover/` and consist of non-empty segments of ASCII letters,
  digits and `- . _ ~`, none `.` or `..` (no query, fragment or
  percent-escape), so the URL a client parses names exactly the path
  the mock serves. A relative `redirect_url` is emitted prefixed with
  the serving mount's base URL; an absolute `http(s)://` one verbatim.
- No two rows share (`mailbox`, `endpoint`).

Lua authoring: `autodiscover_redirect({ mailbox, endpoint?,
redirect_address? | redirect_url? })`, the same validation. Semantics:
[EWS Autodiscover redirects](protocols/ews.md#autodiscover-redirects).

### Public events and contacts

Declare `[[public_event]]` in an `IPF.Appointment` public folder and
`[[public_contact]]` in an `IPF.Contact` public folder. Both allow folder
class subclasses. These records are org-wide, and their ids share the
namespace of `[[public_item]]` and ids minted by EWS mail moves. A folder
with typed rows cannot also contain legacy `[[public_item]]` rows.

```toml
[[public_event]]
id = "offsite"
folder_id = "pf-team-calendar"
start = "2026-06-02"
end = "2026-06-03"
is_all_day = true
time_zone = "America/New_York"
subject = "Offsite"

[[public_folder]]
id = "pf-contacts"
display_name = "Team Contacts"
folder_class = "IPF.Contact"

[[public_contact]]
id = "ada"
folder_id = "pf-contacts"
display_name = "Ada Lovelace"
given_name = "Ada"
surname = "Lovelace"
notes = "Call after 10."
emails = [{ key = "EmailAddress1", value = "ada@example.test", routing_type = "SMTP" }]
phones = [{ key = "BusinessPhone", value = "+47 555 0100" }]
addresses = [{ key = "Business", street = "First & Main", city = "Oslo" }]
```

- Events require `id`, `folder_id`, `start` and `end`. For timed events
  the endpoints carry an offset and use the authored timestamp grammar,
  including the relative form. For all-day events they are dates
  converted at midnight in `time_zone` (default UTC). A named zone can be
  IANA or Windows. Optional fields include `uid`, `subject`,
  `body_text`, `preview`, `location`, `cancelled`, `sensitivity`,
  `free_busy`, `self_response`, `organizer` and `attendees`.
  Organizer and attendee tables use `address` plus optional `name`
  and `routing_type`. An attendee may also specify `role` (default
  `required`, or `optional` / `resource`) and an EWS `response`.
- An event's `kind` defaults to `single`. A `recurring_master` can carry
  a `recurrence` table. Set `pattern` to `daily`, `weekly`,
  `absolute_monthly`, `relative_monthly`, `absolute_yearly` or
  `relative_yearly`. Supply `interval` for daily, weekly and monthly
  patterns, `days_of_week` for weekly and relative patterns,
  `day_of_month` for absolute patterns, `day_of_week_index` for relative
  patterns, and `month` for yearly patterns. Weekly patterns may set
  `first_day_of_week`. Use EWS spellings for weekdays, months and indices
  such as `Monday`, `June` and `First`. The range ends at a positive
  `count`, at `until` (a date), or has no end if both are omitted.
- Each `occurrence` or `exception` is its own row with an opaque fixture
  id, a `master_id` and an `original_start` instant. The loader checks
  that the instant parses and that `master_id` names a
  `recurring_master` in the same folder. It does not check whether the
  instant falls on a slot generated by the master's recurrence rule.
  For a fixture that models a consistent series, supply the original
  slot's start, using midnight in the master's zone for an all-day slot.
  A moved exception can carry a different zone, with its effective
  `start` and `end` on the exception row. EWS calendar range reads select
  staged rows by those effective times, even when `original_start` falls
  outside the master's rule. Author the instance rows for the windows
  you intend to query. The recurrence table controls the master's wire
  projection.
- Contacts require `id` and `folder_id`. Optional fields include
  `display_name`, `given_name`, `surname`, `company_name`, `job_title`,
  `notes` and `distribution_list`. The loader requires a nonempty `key`
  on each `phones` or `addresses` entry and checks uniqueness within
  each list on that contact. Phone entries use `value`. Address entries
  can supply `street`, `city`, `state`, `postal_code` and `country`.
  Email dictionaries use unique keys `EmailAddress1` through
  `EmailAddress3` and can stage SMTP or other routing types.
  A distribution list projects its identity, display name and notes.
- Lua uses `public_event({...})` and `public_contact({...})` with the
  same field names and shared validation. Spell the reserved Lua key as
  `["end"]`.

See `fixtures/ews-public-pim.toml` and its Lua twin for staged examples.


## OAuth (optional)

```toml
[oauth]
enforce = false                          # default: any credential accepted
issuer = "https://saehrimnir.test/oauth" # default; echoed in /oauth/userinfo
```

By default the mail, calendar and contact APIs accept any or no
bearer. Set `enforce = true` to require an active access token on
JMAP, Graph, Gmail, Google Calendar, People, CalDAV, CardDAV and EWS.
This leaves IMAP, SMTP, discovery, linked downloads and the admin
routes unchanged. Upload session URLs for OneDrive and Google Drive
also work without a bearer. JMAP WebSocket connections use the token
for account selection only. OAuth userinfo always requires an active
token. See [OAuth](protocols/oauth.md) for token issuance, userinfo,
invalidation and failure responses.

The Lua loader exposes the same block via the `oauth` builder:

```lua
oauth({ enforce = true, issuer = "https://example.test/oauth" })
```

Both fields are optional and the call may appear at most once per
scenario (a second call returns a load-time error).
`fixtures/jmap-oauth.toml` is the canonical bearer-enforced fixture
and demonstrates the revoked-token-recovery flow harness scripts can
drive against `/oauth/token` + `/test/oauth/invalidate`.

## JMAP server capabilities (optional)

Set `stalwart_jmap` to advertise `urn:stalwart:jmap` and enable
the sent-date query dialect described in the JMAP surface. The default
is false.

```toml
[jmap]
stalwart_jmap = true
```

In Lua, use `jmap({ stalwart_jmap = true })`.

## CalDAV server capabilities (optional)

```toml
[caldav]
scheduling = true   # default
```

```lua
caldav({ scheduling = false })
```

Whether the CalDAV surface exposes explicit RSVP discovery and reply
capture. The mock advertises RSVP by answering both
`CALDAV:calendar-user-address-set` (a usable scheduling email address)
and `CALDAV:schedule-outbox-URL` on the principal.

Set `scheduling = false` to stop serving both properties and return 404 on
`POST /calendars/{user}/outbox/`. A PROPFIND that asks for either property
by name gets it in a 404 propstat. This frees the reserved calendar id
`outbox`. Event reads and writes remain available. See
[calendar-no-scheduling.toml](../fixtures/calendar-no-scheduling.toml).

`schedule_response_xml` is an optional UTF-8 string in `[caldav]` or
`caldav({ ... })`. The outbox serves the string verbatim as its HTTP 200
body on every POST, across all accounts in the fixture. The body defaults
to empty. A nonempty body requires scheduling to be enabled. The loader
leaves the XML as authored, so tests can stage malformed or ambiguous
responses as well as individual recipient results.

```toml
[caldav]
schedule_response_xml = '''
<C:schedule-response xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:D="DAV:">
  <C:response>
    <C:recipient><D:href>mailto:organizer@example.test</D:href></C:recipient>
    <C:request-status>5.1;Service unavailable</C:request-status>
  </C:response>
</C:schedule-response>'''
```

## SMTP provider behaviour (optional)

```toml
[smtp]
file_sent = false   # default
```

```lua
smtp({ file_sent = true })
```

When true, a recorded submission on an authenticated connection also
appears byte for byte with `$seen` in that account's `role = "sent"`
mailbox. An account without a Sent mailbox files nothing. See
[SMTP filing](protocols/smtp.md#filing-into-sent-opt-in) and
[smtp-file-sent.toml](../fixtures/smtp-file-sent.toml).

## Request-ordered change triggers (optional)

Add this trigger to a script containing a step named `arrive-new`.
Use the TOML or Lua form to match your fixture.

```toml
[[announce]]
step = "arrive-new"                            # a `[[change]]` step id
before = "GET /gmail/v1/users/me/messages"     # request-line prefix
nth = 2                                        # default 1, 1-based
hold_until = "GET /gmail/v1/users/me/history"   # optional
```

```lua
announce({
    step = "arrive-new",
    before = "GET /gmail/v1/users/me/messages",
    nth = 2,
    hold_until = "GET /gmail/v1/users/me/history",
})
```

The server applies the named step just before serving the matching
request. Each trigger fires once per run. If several triggers match
the same request, they fire in declaration order. A request rejected
by bearer enforcement does not count.

Use a trigger to put a change between pages without racing a separate
admin request. For example, a backfill can encounter a message that a
concurrent history walk has already announced.

To use `hold_until`, let the client request Gmail history concurrently
on another connection. A client waiting for the held response before
starting history will hit the timeout. Release means the server built
the history response. Check the client separately to know when it
applied that response.

- `before` matches a prefix of the request LINE, `"<METHOD> <path>"`
  with the query string excluded (the same string the request log
  records). Prefix, so `GET /gmail/v1/users/me/messages` also matches
  `.../messages/{id}` hydration reads - a gate that hydrates between
  pages must count those when picking `nth`.
- `nth` is 1-based and counted per trigger across accounts and
  connections. Zero is a load error.
- `step` must name a declared `change` step, checked at load. When the
  trigger fires, the cursor must actually be AT that step - the script
  stays a linear sequence and the trigger only decides WHEN each step
  lands. A mismatch is recorded in the request log and the mutation is
  skipped, rather than firing the wrong step at the right moment.
- Firing goes through the same apply path as
  `POST /test/fixture/step`, so the transition, the per-account state
  advance, and the push fan-out are identical.
- `hold_until` parks the matched request after a successful commit.
  It is a query-free GET request-line prefix that must not overlap
  `before`. Only a matching Gmail history response can release the
  hold. The response must include the announced record after cursor
  and `historyTypes` filtering, for each account whose transition
  carries Gmail history. A step with no Gmail history cannot release
  this way. A five-second timeout serves the held request and records
  `timeout`.
- Match counts are process-volatile. Reset rewinds the fixture and
  cancels outstanding holds with a 409 response. An old history
  request cannot release a hold from the replay.
- Each fire and its barrier outcome appear in the
  [request log](request-log.md#announce-triggers).
- Graph, Gmail, Google Calendar and People can fire triggers. Gmail
  history supplies completion. JMAP, DAV and EWS do not fire triggers.

Canonical fixtures: `fixtures/backfill-race-{created,updated}.lua` and
`fixtures/backfill-late-tombstone.lua`.

## Validation rules

The mock refuses to start (non-zero exit, stderr message) if:

- The TOML or Lua source fails to parse or the Lua script fails at load.
- Any `email.mailbox_ids` references a mailbox not declared in the
  fixture.
- Any `email.mailbox_ids` (or `email_move.mailbox_ids`) names the same
  mailbox twice. An email is in a mailbox at most once; a repeat
  would give it two IMAP UIDs there.
- Any `email.mailbox_ids` is empty. An email has to live somewhere:
  JMAP requires a non-empty `mailboxIds`, IMAP and Graph both need a
  container, and the loader derives an email's account from its
  mailboxes. "Archived" is not the absence of a mailbox - it is
  membership in a `role = "archive"` mailbox, which the Gmail
  projection deliberately renders as NO Gmail label (Gmail's All Mail
  is not a label). Mutations that could otherwise empty the set are
  responsible for honouring this; see the archive section of
  [Gmail](protocols/gmail.md).
- Any `mailbox.parent_id` references a mailbox not declared in the
  fixture.
- A mailbox's role is set but not one of the seven recognized values.
- Two mailboxes share an `id`.
- Two emails share an `id`.
- No `[[account]]` block is declared.
- Two declared accounts share an `id`.
- An account, calendar, or contact folder id is empty, `.` or `..`.
  These ids occupy complete DAV URL path segments. The same rule
  applies to MKCALENDAR's decoded id and to `contact_folder_create`
  when its change step runs.
- A contact folder uses the exact id `default` without `is_default = true`.
  Graph reserves that name for the account's default contact folder.
  Scripted creation applies the same rule when its change step runs.
- An event or contact id is empty, `.` or `..`. These ids also appear
  as bare URL segments in other protocols. The same rule applies to
  `event_create` and `contact_create` in a change script.
- A calendar has id `outbox` while CalDAV scheduling is enabled.
- More than one account is declared and either none or more than
  one is flagged `primary = true`.
- An email without `body_path` has neither `body_text` nor `body_html`.
- `received_at` cannot be parsed.
- An `[[announce]]` trigger has an empty `step` or `before`, an `nth`
  of `0`, or names a `step` no `change` step declares.

To test duplicate messages, give two different fixture ids the same
`Message-ID`. To stage a non-personal account in JMAP, set
`is_personal = false` even on the primary account. This flag alone
does not grant another account access.

## Determinism contract

For repeatable results use the same fixture and referenced files,
request sequence and [run settings](orchestration.md#reproducible-runs).
Initial IMAP UIDs start at 1 in email declaration order within each
mailbox. Account data tokens start at `state` (default `fixture-state`)
and gain a `.N` suffix as that account changes. The JMAP session token
is separate. A change to mail can advance data state while the session
stays the same. Two accounts can have the same token string. Keep
checkpoints separate by account.

Per-account history retains up to 256 transitions. To test expiry,
take a checkpoint and drive more than 256 separate changes on that
account. Operations bundled into one step share a transition. The
protocol pages describe how each feed handles old checkpoints.

## Incremental change scripts

Each `[[change]]` table or Lua `change({...})` call appends a step.
Give each step a distinct `id` so a harness can verify its position.
Drive the script with [`POST /test/fixture/step`](orchestration.md#advance-a-script)
or [announce triggers](#request-ordered-change-triggers-optional).
A failure rolls back the entire step. A successful step advances each
affected account's change feed once for its tracked changes.

Operations run in the order listed below, regardless of where the
keys appear in the step. Within an array they run in array order.
For example, create a contact folder and then a contact in it in one
step. To replace a live event with another of the same id, destroy it
in one step and create it in a later one. Across both steps a delta
walk can report a single update in the same calendar or a deletion and
creation in different calendars.

Append the following step to a Lua fixture that declares `mb-inbox`
and an email `e1` as in the [first fixture](#first-fixture). More examples are in [jmap-incremental.lua](../fixtures/jmap-incremental.lua)
and [jmap-incremental.toml](../fixtures/jmap-incremental.toml).

```lua
change({
    id = "follow-up",
    email_create = {{
        id = "e2",
        mailbox_ids = { "mb-inbox" },
        received_at = "2026-01-15T12:00:00Z",
        from = "carol@example.com",
        subject = "Lunch?",
        body_text = "Free at 12:30?",
    }},
    email_update = {{ id = "e1", keywords = { "$seen", "$flagged" } }},
})
```

### Operations in execution order

- **`email_create`**: array of email tables. Same field set as the
  top-level `email` builder, `attachments` included (TOML
  `[[change.email_create.attachment]]`), under the same rules as a
  baseline email's attachments. Both formats resolve `data_path` and
  `body_path` relative to the fixture file. They check mailbox ids against
  the initial dataset at load and again at apply time. In Lua declare the accounts
  and mailboxes before `change`. A mailbox added by a scripted
  `mailbox_create` cannot be the initial target even in a later step.
  Create the email in a baseline mailbox and use `email_move` after
  the new mailbox exists. The server reserves scripted email ids
  when assigning ids to incoming mail.
- **`email_update`**: array of `{ id, keywords?, mailbox_ids? }`.
  Each is a full-replace of `keywords` and / or the mailbox set, applied
  as JMAP `Email/set` would. At least one of the two fields
  must be present. A `mailbox_ids` that is present but EMPTY is
  rejected at apply time (`invalidPatch`), for the same reason
  `email_move` rejects it at build time and the loader rejects it at
  load time: an email in no mailbox is not a representable state.
  Removing a message is `email_destroy`.
- **`email_reaction`**: array of `{ id, reaction_type?,
  reaction_count?, clear? }`. Sets or clears the Graph reaction
  extended properties on an existing message. Applies as a
  regular update (the id lands in `email_updated`), so the next Graph
  `messages/delta` / JMAP `Email/changes` cycle re-hydrates the
  message. `clear = true` removes BOTH properties (the "reaction
  removed" case) and is mutually exclusive with the value fields; an
  omitted value field with `clear = false` leaves that slot alone, so
  a step can bump the count without restating the owner's reaction.
  An entry naming nothing at all is rejected. Chaining three steps
  (set -> set -> clear) is how a consumer's reaction reconciliation
  becomes observable; `fixtures/graph-reactions.{toml,lua}` stages
  exactly that.
- **`email_move`**: array of `{ id, mailbox_ids }`. Wire-equivalent
  to `email_update` with a `mailbox_ids` full-replace; the step
  handler additionally reports the id under
  `changes.emails.moved` in the response so harness asserts can
  distinguish a move from a flag flip.
- **`email_destroy`**: array of email-id strings.
- **`mailbox_create`**: array of mailbox tables (same fields as
  the top-level `mailbox` builder). Set `account_id` to create a root
  in a secondary account. Omit it to use the primary account for a
  root or the parent's account for a child. Loading rejects an empty
  `id` or an explicitly empty `account_id`. The step rejects unknown
  accounts or parents, a child in a different account from its parent,
  and duplicate ids.
- **`mailbox_update`**: array of `{ id, name?, parent_id?,
  sort_order?, role?, is_subscribed? }`. Use an integer from 0 through
  2147483647 for `sort_order` or the step fails with `invalidPatch`
  unless [`quirks.fixture.out_of_range_sort_order`](#server-quirks) is enabled.
- **`mailbox_destroy`**: array of mailbox-id strings. Apply
  rejects destruction while the mailbox has children or contains mail.
- **`mailbox_reset_uids`**: array of mailbox-id strings. Resets each
  mailbox's IMAP UID space the way a server does after an index
  rebuild: a strictly greater UIDVALIDITY, and its live messages
  renumbered from UID 1 in their existing order (UIDNEXT becomes
  count + 1). Nothing else about the mailbox or its messages changes;
  it records a `mailbox_updated` on the owner's log. The renumbering
  takes effect when the step commits, after every op in it, so
  messages the step creates in the mailbox are renumbered with the
  rest, and a step that fails leaves no partial reset. Apply rejects
  an unknown id and the same id twice in one step. An IMAP session with the mailbox selected is closed
  with `* BYE` (see [IMAP](protocols/imap.md)
  "UID-space reset"). To stage a message that comes back with
  different bytes under the same Message-ID across the rebuild, put an
  `email_destroy` of the old message and an `email_create` of the new
  one - a NEW fixture id, the same `message_id` - in the same step:
  `email_create` runs before `email_destroy`, and a create reusing a
  live fixture id is rejected. `fixtures/imap-uid-reset.{toml,lua}`
  stages exactly that.
- **`event_create`** takes an array of [events](#calendars-and-events-optional).
- **`event_update`** takes an array of patches with `id` and at least
  one of `status`, `subject`, `start`, `end`, `location`, `body_text`,
  `occurrence_edits`. Use [timestamp strings](#timestamps). A zoned
  event interprets the start and end in its own zone.
- **`event_destroy`** takes an array of event ids.
- **`contact_folder_create`**: array of `{ id, display_name,
  account_id?, parent_folder_id?, is_default? }`. A folder with a parent
  inherits its account when `account_id` is omitted. A root with no
  `account_id` belongs to the primary account. Apply rejects duplicate
  ids, missing or foreign parents, unknown accounts, and a second
  default in the resolved account.
- **`contact_folder_update`**: array of `{ id, display_name?,
  parent_folder_id?, clear_parent_folder_id? }`. A new parent must exist
  in the same account and preserve an acyclic hierarchy. In Lua and TOML,
  set `clear_parent_folder_id = true` by itself or alongside a display
  name to clear the stored parent. Omit both parent fields to keep the
  existing parent. The clear flag defaults to false. A parentless folder
  appears under the current default in Graph, or top-level without a
  default. At least one change field is required.
- **`contact_folder_destroy`**: array of folder-id strings. Apply
  rejects destruction while any contact or child folder references
  the folder.
- **`contact_create`**: array of `{ id, folder_id, display_name?,
  account_id?, emails?, phones?, organizations? or company? / job_title? /
  department?, addresses?, notes?, photo?, groups?, malformed_vcard?,
  created_at?, updated_at? }`. Same field shapes and validation as the static
  `contact` builder. Folder reference is validated at apply time so
  a step can create the folder earlier in its op list and a contact
  later.
- **`contact_update`**: array of `{ id, display_name?,
  folder_id?, emails?, phones?, organizations?, company?,
  job_title?, department?, addresses?, notes?, photo?, clear_photo?,
  updated_at?, clear_updated_at? }`. `emails` / `phones` / `organizations` / `addresses`, when
  present, are full-replaces; `company` / `job_title` /
  `department` set the first organization's fields (not together
  with `organizations`); `photo` replaces and `clear_photo = true`
  removes. The result is held to the one-primary-per-list rule.
  `folder_id` must name a declared folder and equal the current one:
  a move is a `contact_destroy` plus a `contact_create`.
- **`contact_destroy`**: array of contact-id strings.
- **`group_create`, `group_update`, `group_destroy`** change the
  [Graph directory](#groups-optional) in that order.
- **`acl_grant`**: array of `{ mailbox_id, identifier, rights? }` -
  the same fields a static `[[acl]]` row carries, `rights`
  defaulting to `"lr"`. Shares an owned mailbox with another
  declared account mid-run (the post-attach ACL addition: a shared
  mailbox granted after the account is already connected). Apply
  time validates the mailbox exists, the identifier is a declared
  account, and the identifier does not own the mailbox; re-granting
  the same rights to the same pair is rejected as a duplicate, while
  re-granting *different* rights re-rights the existing grant (a
  read-only share becoming writable is a real transition).
- **`acl_revoke`**: array of `{ mailbox_id, identifier }`. Withdraws
  the grant (the ACL revocation case). Apply rejects a pair with no
  grant.

  ACL ops run last within a step, so a step may create a mailbox and
  share it in one transition. Both ops advance *two* accounts' state
  tokens - the owner's and the grantee's - because a grant changes
  what the grantee's other-users namespace contains, and a consumer
  polling as the grantee has to see its own state move. The step
  response reports them under `changes.acls.granted` /
  `changes.acls.revoked`, and the live grant set is readable from
  `GET /test/snapshot-state`'s `acls` key. On the IMAP surface the
  effect is immediate and needs no reconnect: `LIST "" "#user/*"`,
  `SELECT`, `MYRIGHTS` and `GETACL` all re-resolve grants from the
  live fixture on every command.

### Stale inventory after email destruction

`stale_inventory_transitions` is an optional unsigned 32-bit integer
on a change step, in both Lua and TOML. It applies to the step's
`email_destroy` ids that existed before the step. The default, `0`,
removes them from listings at commit. A value of `1` keeps their
retirement snapshots through the deletion state and expires them on
the next transition for the owning account. Other accounts' changes
and listing retries leave the window alone.

The saved rows join Gmail message and thread lists and Graph folder
message lists, including tokenless folder delta bootstrap, before
filtering, sorting and paging. Account and folder placement come from
the retired email. A live reissue of an id supersedes its saved
snapshot immediately. Single-object reads and writes use live mail.
Gmail history and incremental Graph delta report the ordinary
deletion. Reset clears the snapshots.

See `fixtures/backfill-stale-inventory.lua` for an inventory page held
until Gmail history serves its tombstones.

### TOML projection

Place each step's id and simple arrays such as `email_destroy`
directly under `[[change]]`. Use a nested array of tables such as
`[[change.email_create]]` or an inline array of tables for operations
with fields. The first four steps below use the mailboxes and emails
in [jmap-incremental.toml](../fixtures/jmap-incremental.toml). The last
two show ACL changes for a separate multi-account setup.

```toml
[[change]]
id = "new"

[[change.email_create]]
id = "email-003"
mailbox_ids = ["mb-inbox"]
received_at = "2026-01-15T12:00:00Z"
from = "carol@example.com"
to = ["test@example.com"]
subject = "Lunch?"
body_text = "Free at 12:30?"
message_id = ["<003@example.com>"]

[[change]]
id = "change"

[[change.email_update]]
id = "email-002"
keywords = ["$seen", "$flagged"]

[[change]]
id = "delete"
email_destroy = ["email-001"]

[[change]]
id = "move"

[[change.email_move]]
id = "email-002"
mailbox_ids = ["mb-archive"]

[[change]]
id = "share"

[[change.acl_grant]]
mailbox_id = "mbx-bob-projects"
identifier = "account-alice"
rights = "lr"

[[change]]
id = "unshare"

[[change.acl_revoke]]
mailbox_id = "mbx-bob-inbox"
identifier = "account-alice"
```

Use fixture field names such as `mailbox_ids`, `parent_id`,
`sort_order` and `is_subscribed` in both TOML and Lua patches.

## Lua callback execution failures

See [Lua scenarios](lua.md) for callback registration, request fields,
bulk generators, delays and exit helpers.

When the dispatcher cannot build the request table, a registered
callback raises an error, or the dispatcher rejects its return value,
the listener refuses that operation before its default handler runs.
Stderr records the protocol, command, `call_index` and the diagnostic.
The client gets fixed diagnostic text in the listener's own error
format:

- JMAP returns a method-level `serverFail`. Later method calls in the
  envelope still run.
- IMAP returns tagged `NO`, subject to the stale-selection check.
- SMTP returns `454` for `AUTH` and `451` for other hooks.
- Gmail and People return HTTP 500 `internalError`, Calendar returns
  HTTP 500 `backendError`, and Graph returns HTTP 500
  `ErrorInternalServerError` for the request or batch item.

The next dispatch still runs its callback, with the next `call_index`
for that protocol and command. To run the default handler, return
`nil` or omit the return value. Other returns must be tables.
A table with an `action` must use the string `"drop"` on SMTP, with
an optional boolean `record`. Other actions and record types on a
drop are dispatch failures. A table without an action uses the tagged
response rules, with the existing `BAD` and `scripted` defaults for
missing or non-string `status` and `message`, respectively.

## Slow-paging recipe (Lua-only)

For a four-second delay on the third JMAP query, add this hook to
a [Lua scenario](lua.md). It counts calls across all pages, retries
and accounts.

```lua
on("jmap", "Email/query", function(req)
    if req.call_index == 3 then
        wait(4000)
    end
end)
```

For delays across an entire protocol see
[latency settings](orchestration.md#inject-delays-and-failures).

## Ambiguous SMTP submission (Lua-only)

To simulate losing the final reply after accepting a message, return
`{ action = "drop", record = true }` from `DATA_END`. Check
`GET /test/smtp/submissions` to distinguish a recorded attempt from
a dropped one with `record = false`. See [SMTP fault injection](protocols/smtp.md#fault-injection-lua-hooks)
for the hook and a complete example.
