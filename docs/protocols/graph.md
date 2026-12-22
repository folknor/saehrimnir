# Microsoft Graph

Point the client at `http://127.0.0.1:<GRAPH port>` from the
[readiness file](../orchestration.md). Graph uses HTTP/1.1, UTF-8 JSON
and the `/v1.0` prefix. Set `--graph-port` to pin the port. If you
use `--listeners`, include `graph`. The same port serves
[EWS and Autodiscover](ews.md) outside `/v1.0`. Send all `/test/*`
requests to the JMAP port. The mock imposes no per-mailbox
concurrency cap.

| To test | Start here |
|---|---|
| Shared mailboxes and address lookup | [Account selection](#multi-account-routing), [directory](#profile-and-directory), [groups](#groups) |
| Mail sync | [Folders](#folder-model), [message lists and search](#message-lists-and-search), [delta](#mail-delta) |
| Mail operations | [Read and update](#read-and-update-messages), [drafts and send](#drafts-and-send), [batch](#batch-requests), [extended properties](#message-extended-properties) |
| Meetings and recurrence | [Calendar](#calendar), [window sync](#calendar-view-and-delta), [edited occurrences](#edited-occurrences) |
| Address books | [Contacts](#contacts), [contact delta](#contact-delta), [master categories](#master-categories) |
| Other client features | [Settings and rules](#settings-and-rules), [webhooks](#webhook-subscriptions), [OneDrive](#onedrive-attachment-hosting), [EWS ids](#translateexchangeids) |
| Failures and assertions | [Lua hooks and request logging](#lua-hooks-and-request-logging) |

## Multi-account routing

By default any credential works. With `[oauth] enforce = true`,
send an active bearer on every Graph request except the returned
OneDrive upload URL. Refusals carry `InvalidAuthenticationToken` and
a `WWW-Authenticate` challenge. See [OAuth](oauth.md).

**Use `/v1.0/users/{user}` for a specific account**, including when
your bearer belongs to a secondary account. Replace `/v1.0/me` in
the examples with that prefix for mail, calendar, contacts, master
categories, profile, group membership, drive and ID translation.

| Where `me` appears | Which account it selects |
|---|---|
| `/me` profile, `/me/memberOf`, `/me/drive`, `/me/translateExchangeIds`, `me/...` webhook resource | Bearer's account, falling back to primary if no token resolves |
| `/me` mail, calendar, contacts, master categories and batch message URLs | Fixture primary, even with a secondary token |
| Literal `/users/me` including batch URLs and subscription resources | Fixture primary |

`{user}` matches the exact account `id`, then the account `name`
(email address, ASCII case-insensitive). An unknown account gives
404 `ResourceNotFound`. Folder ids and aliases resolve within that
account. For instance, `/v1.0/users/shared%40contoso.com/mailFolders/inbox`
selects the Inbox of `shared@contoso.com`. The
[settings and rules](#settings-and-rules) stubs skip these lookups.

Short paths such as `/messages/{id}` below start at the account
prefix. Percent-encode each id as one segment, including embedded slashes.
In queries, encode a literal plus as `%2B`, including in time offsets.
Date-times use a `T` separator, seconds and an optional decimal fraction
of up to nine digits. Offset rules depend on the operation.

## Paging and errors

Collections return a `value` array. Read `@odata.nextLink` until it
disappears. For delta sync save the final `@odata.deltaLink` for the
next cycle. Preserve the returned path and query, including opaque
tokens. A removal looks like `{"id":"m1","@removed":{"reason":"deleted"}}`.

Paging and delta links use HTTP and the request's `Host`, including
the port. Follow them directly on the mock listener. `@odata.context`
is metadata and may name `https://graph.microsoft.com`.
For paging tests, choose URL-safe account and folder ids. Mail and
ordinary contact links can insert those ids without escaping them.

| Collection | Default / maximum `$top` | Delta behavior |
|---|---|---|
| Mail folders and children | 250 / 250 | Walk the tree again |
| Messages | 50 / 256 | Per folder. Unknown state starts a live listing |
| Events and calendar views | 50 / 256 | Per calendar and window. Unknown state gives 410 |
| Contact folders and children | 100 / 250 | Walk the tree again |
| Contacts | 50 / 999 | Default or named folder. Unknown state gives 410 |
| Directory users | 100 / 999 | List or search again |

Ordinary paging accepts `$skip` and gives `$skiptoken` precedence.
`$top=0` requests one row. An invalid skip token gives 400
`InvalidQueryParameter` on mail, contact and directory lists. Ordinary
event and calendar view lists fall back to `$skip` or zero instead.
See each delta section for its continuation rules.

Graph errors generally carry `error.code` and `error.message`.
An unrecognized path gives 404 `ResourceNotImplemented`. Check
[batch results](#batch-requests) individually even on HTTP 200.

## Folder model

`GET /v1.0/me/mailFolders` lists top-level mailboxes in fixture order.
Walk `GET /v1.0/me/mailFolders/{id}/childFolders` recursively for
descendants. Both support `$count=true` for `@odata.count` before
paging. `GET /v1.0/me/mailFolders/{id}` accepts a literal id first,
then a case-insensitive alias. An absent folder gives 404
`ErrorItemNotFound`.

| Alias | Fixture `role` | `wellKnownName` |
|---|---|---|
| `inbox` | `inbox` | `inbox` |
| `drafts` | `drafts` | `drafts` |
| `sentitems` | `sent` | `sentItems` |
| `deleteditems` | `trash` | `deletedItems` |
| `junkemail` | `junk` | `junkEmail` |
| `archive` | `archive` | `archive` |

Folders also carry `id`, `displayName`, `parentFolderId` (null at the
top), `childFolderCount`, `totalItemCount` and `unreadItemCount`.
Message counts include direct members only. A message without `$seen`
counts as unread. Role-less and Important folders have null `wellKnownName`.

### Folder mutation

Use these paths under the account prefix.

| Request | Body | Success |
|---|---|---|
| `POST /mailFolders` or `POST /mailFolders/{parent}/childFolders` | `{"displayName":"Work"}` | 201 with a new `mock-mailbox-N` folder |
| `PATCH /mailFolders/{id}` | `{"displayName":"Office"}` | 200 with renamed folder |
| `POST /mailFolders/{id}/move` | `{"destinationId":"msgfolderroot"}` for the top level, otherwise a folder id or alias | 200 with moved folder |
| `DELETE /mailFolders/{id}` | None | 204 |

Creation needs a nonempty name. A missing or foreign parent or source
returns 404 `ErrorItemNotFound`. Missing, empty, unknown, foreign or
cyclic move destinations give 400 `ErrorInvalidRequest`. So does a
sibling or projected mailbox name collision on create, rename, move
or recoverable delete. Refusals leave the tree unchanged. New ids are
not reused after deletion. JMAP `Mailbox/changes` sees folder changes.

**Deleting a folder** depends on its position.

- A role-bearing folder or any ancestor of one returns 400
  `ErrorDeleteDistinguishedFolder`.
- Outside Deleted Items, deletion moves the whole subtree, including
  messages, under the `trash` mailbox. Without that mailbox the
  request returns 400 `ErrorInvalidRequest`.
- Inside Deleted Items, deletion permanently removes the subtree
  and destroys all its messages, even those also in other folders.
  The messages disappear across protocols.

## Message lists and search

Use `GET /v1.0/me/messages` across the account or
`GET /v1.0/me/mailFolders/{id}/messages` within a folder.
`parentFolderId` is the first mailbox on account-wide and individual
reads, and the requested folder on folder lists. Filters see that same
value. `$select` does not narrow the message. Use `$expand=attachments`
or `$expand=singleValueExtendedProperties` to populate those arrays.
`$count=true` includes the result count before paging, after any search cap.

With [graph-search.toml](../../fixtures/graph-search.toml), try these
queries on `/v1.0/me/messages`. The table shows decoded query values.

| Query | Ids in response order |
|---|---|
| `$filter=contains(subject,'PLAN')` | `m2`, `m1` |
| `$search="subject:plan"` | `m1`, `m2` |
| `$search="subject:"plan""` | `m1` |
| `$filter=categories/any(c:c eq 'Red')` | `m1` |
| `$search="category:"Red""` | `m1`, `m2` |

### OData filters

Plain lists and `$filter` sort by descending `receivedDateTime`, then
ascending Graph id. The only supported `$orderby` is `receivedDateTime desc`.
Combine predicates with parentheses, `and`, `or` and `not`.

- `contains(subject,'text')` and `contains(body/content,'text')`
  match case-insensitive substrings. Body searches see both stored
  representations, even when HTML wins on read.
- `eq` and `ne` compare `conversationId`, `parentFolderId` and `id`
  exactly, `subject` and `from/emailAddress/address` case-insensitively,
  and `isRead`, `isDraft` and `hasAttachments` as booleans.
- Compare `receivedDateTime` and `sentDateTime` with `eq`, `ne`, `lt`,
  `le`, `gt` or `ge`, for example `receivedDateTime ge 2026-01-10T00:00:00Z`.
  An offsetless literal means UTC. Fractions participate in comparisons.
- `categories/any(c:c eq 'Red')` tests exact membership.
- `singleValueExtendedProperties/any(ep:ep/id eq '...' and ep/value eq '...')`
  matches both strings on the same property. This includes opaque pairs
  saved on JSON draft creation, useful to recover a draft after a lost
  response. For recognized ids it compares the projected string value.

### Keyword search

`$search` sorts by descending `sentDateTime`, then ascending Graph id,
and stops at 1000 results. The parser strips one surrounding pair of
double quotes. Use `AND`, `OR`, `NOT`, parentheses or implicit AND.
Words are alphanumeric and case-insensitive. Unquoted terms match
word prefixes. A quoted phrase matches whole words within one value.

- A bare term searches sender, subject and body. Scope with `from:`,
  `subject:`, `body:`, `attachment:` (filename) or `category:`.
- `to:`, `cc:` and `bcc:` search only the named list. `recipients:`
  covers all three. Addresses and display names are searchable.
- `hasattachment:true` and `hasattachments=false` illustrate the two
  spellings and operators for a boolean.
- `sent` and `received` take a UTC date such as `received>=2026-01-10`.
  Use `:` or `=` for the day, or `>=`, `>`, `<=`, `<`.

Unsupported expressions, including `contains` on a sender, return
400 `BadRequest`. So does combining `$search` with `$filter` or `$orderby`.

## Mail delta

Use `GET /v1.0/me/mailFolders/{id}/messages/delta`. There is no
account-wide message delta. This example uses
[graph-search.toml](../../fixtures/graph-search.toml) to show how
a move appears in the source folder.

1. GET `/v1.0/me/mailFolders/inbox/messages/delta?$top=1`. Expect
   `m2` followed by `m1` on the next page. Save the final delta link.
2. POST `{"destinationId":"archive"}` as JSON to `/v1.0/me/messages/m1/move`.
3. GET the saved link. Expect a removal for `m1`. Save the new delta
   link and read it again for an empty `value` array.

A fresh walk pages by descending received time, then ascending Graph
id. `$expand` works here too. List search, filter and ordering options
do not limit delta. Pages use offsets into the current data and the
last page captures the account state. Avoid changing messages during
this walk if the test needs a consistent initial inventory.

Use `?$deltatoken=latest` to skip the inventory and get an empty page
with the current delta link. A recognized state returns all changes
in one response, even with `$top`. Compare membership at the two ends
of the interval.

| At start | At end | Result for a touched message |
|---|---|---|
| Absent | Present | Full message |
| Present | Present | One updated message, including a draft content edit |
| Present | Absent | Removal, including a move out |
| Absent | Absent | No row |

Live rows precede removals. An unknown, malformed or expired delta
token falls back to a paged listing of live messages, with no signal
that the client should discard old rows. Keep links separate per
account and folder. Restart from scratch after a fixture reset, since
account state strings can repeat.

A [scripted stale inventory](../fixture-format.md#incremental-change-scripts)
can include retired messages in the ordinary folder list and tokenless
delta walk. Those rows participate in sorting and paging. Account-wide
lists, individual reads, writes and tokened delta use live mail.

## Read and update messages

Use the account prefix followed by `/messages/{id}`, even if you
found the message on a folder list. A missing message gives 404
`ErrorItemNotFound` on these operations.

| Request | Result |
|---|---|
| `GET /messages/{id}` | 200 with the [message](#message-model) |
| `GET /messages/{id}/$value` | RFC 822 bytes as `text/plain`, identical to [IMAP](imap.md) `BODY[]` |
| `PATCH /messages/{id}` | 200 with the updated message |
| `POST /messages/{id}/move` | 201 with the moved message |
| `DELETE /messages/{id}` or `POST /messages/{id}/permanentDelete` | 204. Both permanently delete the message from every folder |

A direct single-message GET also sends `ETag` as an HTTP header.
In a batch, read the tag from the JSON body.

PATCH, move and both delete forms accept the current weak `@odata.etag`
in `If-Match`. Omit the header or use `*` to skip the version check
on an existing item. A mismatch gives 412 `ErrorPreconditionFailed`
and leaves the item alone. This works in batches too.

For a move, send `{"destinationId":"archive"}` or another folder id or
alias in the same account. The destination becomes the only membership.
A missing, empty, unknown or foreign destination gives 400
`ErrorInvalidRequest`. A move keeps the Graph id but can change the
[EWS handle](#translateexchangeids).

PATCH can change any message's metadata. System keywords such as
`$seen`, `$flagged` and `$draft` are ASCII case-insensitive on reads
and writes. Category names are case-sensitive.

- `isRead` sets or clears `$seen`. A `flag.flagStatus` string of
  `flagged` (any case) sets `$flagged`. Other strings clear it.
- `categories` replaces the non-system keywords with the distinct
  strings in the array. Use `[]` to clear them. Names starting with
  `$`, including `$draft`, are reserved for system flags. A reserved
  name, a non-string entry or a non-array value rejects the whole
  PATCH with 400 `ErrorInvalidRequest`, including in a batch.
  With [`quirks.graph.lossy_message_categories`](../fixture-format.md#server-quirks),
  a non-array leaves categories alone. An array replaces them with only
  its valid entries. For example, `["Work", null, "$draft"]` stores
  just `Work` and leaves draft status alone. Other valid edits in the
  same PATCH still apply.
- `importance` accepts `low`, `normal` or `high`. Anything else,
  including null, refuses the entire PATCH with 400 `ErrorInvalidRequest`.
  An importance change leaves MIME bytes and IMAP UIDs intact.
- [Extended properties](#message-extended-properties) have separate
  rules. A direct PATCH can include one `SystemTime 0x3FEF` string.
  This records a `deferred-send` acknowledgement in the
  [request log](../request-log.md). It does not schedule delivery.
  A batched PATCH refuses this stamp.

Unsupported top-level PATCH fields and wrongly typed read or flag
values can be ignored. A successful PATCH can still appear
as an update in delta even when no visible field changed. Check the
returned item when testing writeback.

### Message model

| Graph field | Fixture value or behavior |
|---|---|
| `id`, `@odata.etag`, `conversationId` | Graph id, weak revision tag and fixture thread id |
| `subject`, `bodyPreview` | Subject and preview, null when absent |
| `body` | `contentType` and `content`. Stored HTML wins even if empty, otherwise plain text |
| `from` | First sender as `{"emailAddress":{"address":"alice@example.com","name":"Alice"}}` or null |
| `toRecipients`, `ccRecipients`, `bccRecipients`, `replyTo` | Arrays of the same recipient shape |
| `receivedDateTime`, `sentDateTime` | UTC, second precision |
| `parentFolderId` | Folder on the current list, otherwise first membership |
| `isRead`, `isDraft`, `flag.flagStatus` | `$seen`, `$draft`, and `flagged` or `notFlagged` according to `$flagged` |
| `categories` | Keywords without a leading `$` |
| `importance`, `inferenceClassification` | Initially `normal` and always `focused`, respectively |
| `isReadReceiptRequested` | Defaults to `false`. Set `graph_read_receipt_requested = true` on a TOML or Lua email to request a receipt. Persists on send without adding a MIME header |
| `internetMessageId` | First fixture `message_id` or null, even for raw mail |
| `hasAttachments` | Stored attachment flag |
| `attachments`, `singleValueExtendedProperties` | Empty arrays unless expanded |

`internetMessageHeaders` lists `name` and `value` pairs in wire order,
unfolded with leading whitespace removed. The source is the same header
block as `$value`, IMAP `BODY[HEADER]` and JMAP `header:*`. Use
`body_raw_bytes` to stage headers such as `Authentication-Results` or
`List-Unsubscribe`. The separate convenience fields still use the
fixture's structured values.

### Attachment model

Use `$expand=attachments` on a message, list or mail delta, or call
`GET /messages/{id}/attachments` and `GET /messages/{id}/attachments/{aid}`.
The attachment id is the fixture blob id. Each JSON
`#microsoft.graph.fileAttachment` carries `id`, `name`, `contentType`,
`size`, `isInline`, optional `contentId` and standard-base64
`contentBytes`, even for large files. `lastModifiedDateTime` is fixed
at `1970-01-01T00:00:00Z`.

For bytes with the attachment's media type append `/$value` to the
single-attachment path. Both individual JSON and byte reads apply
[attachment latency](../orchestration.md). A missing attachment
or message here gives 404 `ResourceNotFound`. Build the path with
the original account prefix and encoded ids. The returned attachment
`@odata.id` always uses `/me` and interpolates ids literally.

## Drafts and send

Create a draft with `POST /v1.0/me/messages`. Expect 201 and a message
with `isDraft: true`. Declare a `drafts` mailbox or the mock will use
the account's first mailbox. With no mailbox it returns 404
`ErrorItemNotFound` before reporting body errors.

For `application/json`, send an object like this one.

```json
{
  "subject": "Meeting notes",
  "body": {"contentType": "text", "content": "Notes attached."},
  "toRecipients": [{"emailAddress": {"address": "bob@example.com"}}],
  "attachments": [{
    "@odata.type": "#microsoft.graph.fileAttachment",
    "name": "notes.txt",
    "contentType": "text/plain",
    "contentBytes": "Tm90ZXM="
  }]
}
```

All fields are optional. The other accepted keys are `from`,
`ccRecipients`, `bccRecipients`, `replyTo`, `isReadReceiptRequested`
and `singleValueExtendedProperties`. An attachment can also carry
`isInline` (default false) and a bare `contentId` without whitespace
or angle brackets. Use standard base64. Invalid JSON gives 400
`BadRequest`. Unknown top-level fields (including `importance` and
`internetMessageHeaders`), malformed content and unsupported attachment
types give 400 `ErrorInvalidRequest`.

For `text/plain`, send standard base64 of the RFC 822 bytes. Invalid
base64 gives 400 `ErrorMimeContentInvalidBase64String`. The mock
parses MIME headers, bodies and attachments. Both creation paths
can join an existing conversation based on reply headers and subject.
See [threading](../fixture-format.md#threading).

### Edit a structured draft

PATCH `/messages/{id}` with any subset of the JSON content fields.
Omitted fields keep their values. A null `from` clears the sender.
Recipient arrays replace their lists, including `[]` to clear.
A body requires string `content` and `contentType` of `text` or `html`
(case-insensitive). It replaces both previous representations with
the supplied one, even for empty content. A changed body clears
the preview. `isReadReceiptRequested` takes a boolean.

The message must already have `$draft`. A sent message gives 400
`ErrorInvalidPropertyUpdateSentMessage`. A raw-MIME draft, a raw
header shadowing the field being edited, malformed content or
`attachments` in PATCH gives 400 `ErrorInvalidRequest`. A refusal
applies none of the changes. See [reply threading](#reply-threading)
for the two writable MIME properties.

### Send a message

`POST /messages/{id}/send` returns 202. With a `sent` mailbox the
mock moves the message there, keeping attachments and removing
`$draft` in the same change. Without one it still returns 202 and
leaves the message untouched. An unknown id gives 404. The action
also accepts an existing non-draft. It does not deliver a copy to
the recipient's inbox.

### Draft content identity

A content change to subject, body, sender, recipients or reply headers
has different effects depending on the reader. Flags, importance,
reactions, last-verb and receipt metadata, and replaying identical
content, do not replace the underlying message.

- Graph keeps the original item id, conversation, fixture order and
  current EWS handle. Delta and webhooks report an update. A later
  deletion through any protocol removes that same Graph id.
- JMAP sees the old Email destroyed and a new `mock-email-N` created.
  An IMAP `\Deleted` draft stays hidden from JMAP at both ends.
  The old Email and its `blob-<id>` URLs stop resolving. An existing
  `EmailSubmission` keeps the old Email id.
- Gmail history reports `messagesDeleted` and `messagesAdded`.
  A Gmail draft handle follows the replacement. IMAP expunges the old
  UID and assigns a new UID in every mailbox.

Retired ids remain reserved until `POST /test/fixture/reset`.
Scripts cannot recreate one or introduce conflicting blob ids.

## Batch requests

Send `POST /v1.0/$batch` with relative URLs. The `/v1.0` prefix inside
each URL is optional. Try this batch with `graph-search.toml`.

```json
{
  "requests": [
    {"id":"1", "method":"PATCH", "url":"/me/messages/m1", "body":{"isRead":true}},
    {"id":"2", "method":"GET", "url":"/me/messages/m1"},
    {"id":"3", "method":"GET", "url":"/me/messages/missing"}
  ]
}
```

Expect HTTP 200 and a `responses` array. Each entry has `id`,
`status`, `headers` and `body`. Here the statuses are 200, 200 and 404. The second
item sees `isRead: true`. Items run in input order and can interleave
with other requests. A failure leaves prior writes intact and later
items still run. A missing or non-array `requests` yields no responses.

- Supported items are message GET, PATCH, DELETE, `move`,
  `permanentDelete`, extended-property collection GET and property
  DELETE. Other methods or suffixes under a message id, including
  `send` and attachment reads, give 501 `ResourceNotImplemented`.
  Other paths and unknown accounts give 404.
- Supply `If-Match` in each conditional write's `headers`. A PATCH
  followed by a move with the pre-PATCH tag can fail the move with 412.
- For a shared mailbox, encode user and message ids separately as in
  `/users/shared%40contoso.com/messages/AAMkAGI2%2B9%2FxZ0%3D`.
  See [graph-reserved-ids.toml](../../fixtures/graph-reserved-ids.toml).

## Message extended properties

Read properties on `GET /messages/{id}` with
`$expand=singleValueExtendedProperties` or read the `value` array
of `GET /messages/{id}/singleValueExtendedProperties`. Both work
inside `$batch`. Expansion also works on lists and mail delta.
To request just the reply headers use the following decoded options.

```text
$expand=singleValueExtendedProperties($filter=id eq 'String 0x1042' or id eq 'String 0x1039')
$filter=id eq 'String 0x1042' or id eq 'String 0x1039'
```

The first line goes on the message and the second on the property
collection. You can combine the expansion with `attachments(...)`
using a comma. Without a property filter both forms return every
supported property present. Each entry has string `id` and `value`,
even for numbers. An absent property is omitted. A known message
with no matches returns 200 and an empty array.

Only `id eq '...'` clauses joined by `or` are supported here. An
unknown id selects nothing. Other expressions and malformed expansion
syntax give 400 `BadRequest`. Property ids match case-insensitively
with flexible whitespace between parts. The type must match.

Clear a present property with
`DELETE /messages/{id}/singleValueExtendedProperties/{propertyId}`
directly or in a batch. Encode spaces as `%20`. Success gives 204,
an unknown message or unknown or absent property gives 404.
Property DELETE does not check `If-Match`. Opaque draft lookup pairs
are searchable only. These reads and clears cover the five properties
below.

### Message reactions

| Property id | Field on `[[email]]` |
|---|---|
| `String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name OwnerReactionType` | `reaction_type` |
| `Integer {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name ReactionsCount` | `reaction_count` |

Use the `email_reaction` step in [graph-reactions.lua](../../fixtures/graph-reactions.lua)
to change reactions during sync. They appear in the next delta.
Message PATCH and JSON draft creation refuse either reaction id
with 400 `ErrorInvalidRequest`.

### Last verb executed

PATCH `Integer 0x1081` with a signed 32-bit integer as a string,
for example `"102"` for reply or `"104"` for forward. This marker
starts unset and each write replaces it. Duplicate ids, invalid
integer strings and JSON draft creation with this marker give
400 `ErrorInvalidRequest`.

### Reply threading

| Property id | MIME header |
|---|---|
| `String 0x1042` | `In-Reply-To` |
| `String 0x1039` | `References` |

Reads use the first matching header in `$value`, including on raw mail.
Unfolding removes line breaks, retains continuation whitespace and
strips one leading space after the colon. A present empty field reads
as `""`.

On JSON draft creation or structured draft PATCH, put an array of
string pairs in `singleValueExtendedProperties`, for example
`[{"id":"String 0x1042","value":"<parent@example.com>"}]`.
A change or clear edits the actual MIME header and follows the
[draft identity rules](#draft-content-identity). Clearing a present
field requires the same writable draft as setting it.

The mock refuses duplicate threading ids, blank values, controls,
leading, trailing or repeated spaces, or a line longer than 998 bytes
including the field name, colon and space. These give 400
`ErrorInvalidRequest`. No other message-id grammar is enforced.
PATCH refuses unrecognized property ids, while JSON draft creation
can store them as [lookup pairs](#odata-filters).

## Calendar

Use [graph-calendar-small.toml](../../fixtures/graph-calendar-small.toml)
for a default calendar `cal-work` with two events and an empty
`cal-personal`. Paths below follow `/v1.0/me` or `/v1.0/users/{user}`.

| Request | Behavior |
|---|---|
| `GET /calendars` | All listed calendars in declaration order, one page |
| `GET /calendar` | Marked default, otherwise the first listed calendar. 404 if none |
| `GET /calendars/{cal}` | Literal id, even for `default` |
| `GET /calendars/{cal}/events` | Stored single events and series masters in fixture order |
| `GET /calendars/{cal}/calendarView` | Single events and individual occurrences in a window |
| `GET /calendars/{cal}/calendarView/delta` | Sync one window |
| `POST /calendar/events` or `POST /calendars/{cal}/events` | 201 with a new `mock-event-N` in the default or named calendar |
| `GET /events/{id}` | One single event, master or live occurrence |
| `PATCH /events/{id}` | 200 with the updated event |
| `DELETE /events/{id}` | 204. Delete the event or exclude that occurrence |
| `POST /events/{id}/{action}` | RSVP with `accept`, `decline` or `tentativelyAccept` |

Single-event paths also work as `/calendars/{cal}/events/{id}`,
including actions. The event must belong to that calendar. Use the
plural calendar route to list events. The singular `/calendar/events`
only accepts creation.

Each calendar carries `id`, `name`, `color`, the actual `isDefaultCalendar`
flag, `canShare: false` and `canViewPrivateItems: true`. Only
`access_role` of owner or writer gives `canEdit: true`. Other roles
can read but all event writes, including occurrence edits and RSVPs,
return 403 `ErrorAccessDenied` on a resolved target.

Missing or unlisted calendars and their events give 404
`ResourceNotFound`, even on an individual event URL or a saved
continuation. If [CalDAV](caldav.md) restores the collection with
MKCALENDAR, retained events keep their ids and versions. A retained
delta link can resume.

### Calendar view and delta

With the example fixture this window returns just `ev-001`.

```text
GET /v1.0/me/calendars/cal-work/calendarView?startDateTime=2026-01-01T00:00:00Z&endDateTime=2026-02-01T00:00:00Z
```

Both bounds are required. Missing or invalid date-times and an end
at or before the start give 400 `ErrorInvalidParameter`. Offsetless
means UTC and fractions count. The window has no duration cap.

Rows must end after the lower bound and start before the upper bound.
They sort by effective start, then id. Expect `singleInstance`,
`occurrence` and edited `exception` rows. Excluded slots and series
masters are absent.

For both `/calendars/{cal}/events` and `/calendars/{cal}/calendarView`,
follow `@odata.nextLink` as returned. It keeps the account and calendar
path, `$top`, any window bounds and other query parameters. A new
`$skiptoken` replaces the previous offset. Each page reads live data.

With [`quirks.graph.omit_calendar_top`](../fixture-format.md#server-quirks),
the first page honors `$top` but the link omits it. Following the link
uses the default page size of 50. The cursor, host, path, window and
other query parameters stay intact. Delta paging is unchanged.

To sync the same window, append `/delta` before the question mark.

1. Start with both bounds. Each round freezes the rows and page size
   when it starts. `Prefer: odata.maxpagesize=10` takes precedence over
   `$top`. Writes during paging appear in the next round.
2. Follow each `@odata.nextLink`. Save the final `@odata.deltaLink`.
   The same snapshot of the same window gives the same token.
3. Fetch that link for new and changed rows, then a removal for each
   id that left the window. This includes deletions, exclusions,
   calendar changes, moves outside the window and replaced occurrence
   ids. An edit inside the window gives one changed row. A move in
   gives the row at its new time.

Each round reports the net difference. It does not replay intermediate
changes or report activity wholly outside the window. Links survive
`POST /test/fixture/reset` and compare against the restored data.

| Failure | Response |
|---|---|
| Different account, calendar or bounds for a known token, only one bound supplied, or both token types together | 400 `ErrorInvalidParameter` |
| Unknown or evicted state, altered skip token or `$deltatoken=latest` | 410 `syncStateNotFound`. Restart with both bounds |
| A round too large to retain | 507 `ErrorQuotaExceeded`. Narrow the window |

### Event fields and writes

Create with a JSON object containing `start` and `end`. For example,
POST this to `/v1.0/me/calendar/events`.

```json
{
  "subject": "Team call",
  "start": {"dateTime":"2026-03-23T09:00:00", "timeZone":"Europe/Oslo"},
  "end": {"dateTime":"2026-03-23T09:30:00", "timeZone":"Europe/Oslo"},
  "recurrence": {
    "pattern": {"type":"weekly", "interval":1, "daysOfWeek":["monday"]},
    "range": {"type":"numbered", "startDate":"2026-03-23", "numberOfOccurrences":2}
  }
}
```

The two calls stay at 09:00 Oslo time across the DST change. In UTC
they start at 08:00 on March 23 and 07:00 on March 30.

POST and sparse PATCH also accept `body.content`, `location.displayName`,
`isAllDay`, `attendees`, `showAs` and `sensitivity`. The response
includes `calendarId` and read-only `isCancelled`. Bodies read back
as text. A staged `bodyPreview` and `organizer.emailAddress` appear
when available. Unrecognized properties are ignored.

- `showAs` accepts `free`, `tentative`, `busy`, `oof`,
  `workingElsewhere` or `unknown`.
- `sensitivity` accepts `normal`, `personal`, `private` or
  `confidential`. On stored events null clears either field.
  Invalid values give 400 `BadRequest`.
- Supply `attendees` as a replacement array of `emailAddress` objects
  wrapped in attendee rows, for example
  `[{"emailAddress":{"address":"bob@example.com"},"type":"optional"}]`.
  Types are `required` (default), `optional` and `resource`. Omit
  `attendees` on PATCH to keep the list or send `[]` to clear it.
  URI-only participants stay stored but hidden. Retained attendees
  keep their RSVP and richer metadata compatible with the supplied type.
- A non-array `attendees` (including null) or a single malformed row
  rejects the whole POST or PATCH with 400 `BadRequest`. For a bad row,
  `error.message` gives its zero-based index. Each row needs a valid mailbox
  in `emailAddress.address`. Use a string for a display name. If you
  supply `status`, include a recognized `response` such as `accepted`,
  `declined`, `tentativelyAccepted` or `notResponded`.
- With [`quirks.graph.lossy_attendees`](../fixture-format.md#server-quirks),
  POST and PATCH ignore a non-array `attendees`. An array replaces the
  roster even if every row is skipped. Rows without a valid mailbox
  disappear. A malformed name, type or RSVP defaults to an empty name,
  `required` or `notResponded` respectively. The usual rules for retained
  attendees still apply. This includes edits to one occurrence.
- RSVP updates the selected account's own attendee. The reply is 202
  even if that address is absent and nothing changes. Multiple matches
  or an unsupported action give 400. Read the answer in
  `attendees[].status.response` and, for a unique account match,
  `responseStatus.response`. The action ignores the request body.
  Response times are fixed at `0001-01-01T00:00:00Z`.

Individual GETs, stored event lists and create/PATCH responses include
`changeKey` and weak `@odata.etag`. A timezone reread keeps the key.
Occurrence keys identify their slot and advance with the series.
For PATCH and DELETE, omit `If-Match` or send `*` or the exact weak tag.
A mismatch returns 412 `ErrorPreconditionFailed`. Window and delta
rows omit version fields. Fetch the individual event for its tag.

### Time zones and all-day events

A `dateTime` may include a fraction such as `.0000000`. Explicit
offsets determine the instant. Otherwise `timeZone` places the wall
clock, defaulting to UTC. Both IANA and Windows ids work. An unknown
or non-string zone gives 400 `BadRequest` even with an explicit offset.

The mock keeps one zone for both `originalStartTimeZone` and
`originalEndTimeZone`. A supplied `recurrence.range.recurrenceTimeZone`
wins. Otherwise creation and a new start on a single event use the
start zone. Patching a series keeps its existing zone. An end in a
different zone still resolves to its own instant. Windows ids map to
IANA, for example `W. Europe Standard Time` to `Europe/Berlin`.
An offsetless start in a DST gap resolves to an instant but keeps the
written clock for future occurrences in that zone.

- Timed reads return UTC. POST and PATCH compare the resolved
  instants. An end before the start gives 400 `ErrorInvalidRequest`.
  Equal instants are allowed. Moving just the start keeps the end
  instant unless the event has a stored duration. To move both ends
  of a Graph-created event, send both in the same PATCH.
- With [`quirks.graph.reversed_timed_events`](../fixture-format.md#server-quirks),
  POST and PATCH can store an earlier end on a timed event, series
  master or [individual occurrence](#edited-occurrences). GET returns
  the reversed endpoints. A reversed master generates zero-duration
  occurrences. An end set on one occurrence keeps its value. Both
  window bounds, the adjacent-day rule and all-day checks still apply.
- A series normally repeats the exact elapsed span. A duration written
  through another protocol counts nominal days from each occurrence's
  local clock. Moving only the start carries that duration along.
  An explicit end replaces it.
- All-day dates come from the written digits. Use midnight in the
  same zone for both endpoints, with an exclusive end after the start.
  A supplied end at or before the start gives 400. Moving just the
  start to or beyond the old end advances the end to the following day.
- Range checks use midnights in the written zone (including explicit
  UTC), otherwise the calendar's `time_zone`, otherwise UTC. Changing
  a timed event to all-day can retain its zone. Ordinary responses
  show the date labels at UTC midnight.
- To read local midnight labels, send
  `Prefer: outlook.timezone="<originalStartTimeZone>"` on an
  individual all-day GET, substituting the exact returned zone name.
  Both bounds then have offsetless times and the requested zone.
  The mock uses a multiword Windows name when it maps back to the
  same zone, otherwise the IANA name or `UTC`.

### Recurrence

`recurrence` needs both `pattern` and `range`. The event's `start`
determines the first occurrence. If you send `range.startDate`, use
a valid `YYYY-MM-DD` date. It does not override the event start.
The returned `range.startDate` and default weekday,
month and day come from that local start. A reshaped series must
start on a whole second and match its own pattern or the write gives 400.

- Patterns are `daily`, `weekly`, `absoluteMonthly`, `relativeMonthly`,
  `absoluteYearly` and `relativeYearly`. A relative pattern requires
  one weekday in `daysOfWeek` and an `index` of `first` (default),
  `second`, `third`, `fourth` or `last`. Relative yearly also requires `month`.
- `pattern.interval` defaults to 1. Use integers from 1 to 4294967295
  for the interval, 1 to 12 for a yearly `month` and 1 to 31 for
  `dayOfMonth` on absolute patterns.
  A malformed value, including null or a quoted number, rejects the
  whole POST or PATCH with 400 `BadRequest`.
- Use an array of weekday names such as `["monday"]` in `daysOfWeek`.
  Weekly patterns default to the start weekday for an omitted or
  empty array. A non-array or invalid day name on a weekly or relative
  pattern gives 400.
  Weekly `firstDayOfWeek` controls which weeks an interval skips.
  Graph writes default to Sunday. A stored rule lacking a week start
  reads as Monday.
- Use `noEnd` (default), `numbered` with `numberOfOccurrences` or
  `endDate` with an inclusive local `endDate`. A numbered range requires
  an integer count from 1 to 4294967295. A missing or invalid count
  gives 400 `BadRequest` on POST or PATCH. Unsupported pattern and
  range types also give 400.
  A stored timestamp cutoff reads as its local date if the series
  clock has not passed the cutoff, otherwise the preceding date.
- A stored rule appears as `recurrence` only if Graph can describe
  it. For example, a daily rule restricted to weekdays at interval
  one reads as weekly. A single weekday with one position 1 through
  4 or -1 can read as an ordinal. Rules using week numbers, days of
  year, multiple month days or unsupported ordinals can have no
  `recurrence` on the master. Use `calendarView` for the actual slots.

Three independent [fixture switches](../fixture-format.md#server-quirks)
under `[quirks.graph]` change recurrence writes on POST and PATCH.
Check a bounded `calendarView` to see which dates the server stored.

| Switch | Effect when true |
|---|---|
| `lenient_recurrence` | Treat malformed optional `interval`, `month`, `dayOfMonth`, `index`, `firstDayOfWeek` and `range.startDate` as omitted. Also ignore a non-array `daysOfWeek` and non-string `range.type` or `range.recurrenceTimeZone`. Invalid weekday entries, unknown zone or range names and missing required selectors still give 400. |
| `unbounded_numbered_range` | A numbered range with a missing or invalid count becomes `noEnd`. A valid count still limits expansion. |
| `yearly_day_in_every_month` | For `absoluteYearly` with a day and no month, repeat on that day in every month that has it in each selected year. The master omits `recurrence` because Graph cannot express this rule. |

### Edited occurrences

An occurrence carries `seriesMasterId` and the generated slot's UTC
`originalStart`. It omits `recurrence`. Its id is
`{masterId}_{YYYYMMDDTHHMMSSZ}` for timed events or
`{masterId}_{YYYYMMDD}` for all-day. Reserve these shapes for generated
ids. A missing or deleted slot returns 404. If a stored event occupies
the reserved namespace, lookup and window reads can return 500.

- PATCH can override `subject`, `body`, `location`, `attendees`, `start`,
  `end` and `showAs` for one slot. Other fields follow later master
  edits. A start-only change also fixes the resulting end for this
  slot. Changing `isAllDay`, specifying `sensitivity` or sending a
  non-null `recurrence` gives 400.
- The new start day in the series zone must stay strictly between the
  adjacent live occurrences' days. Crossing that boundary gives 400
  `ErrorOccurrenceCrossingBoundary`. A moved exception retains its id
  and `originalStart` but appears at its effective time.
- A per-occurrence RSVP overrides later series answers, even if the
  answer initially matched the master. DELETE removes the edit and
  excludes that slot.
- Reshaping a master discards edits and exclusions on slots it no
  longer generates. They do not revive when the pattern changes back.
  A change leaving an edit with its end before its start gives 400
  unless it is timed and `quirks.graph.reversed_timed_events` is on.

### Extra occurrences (RDATE)

Fixture, CalDAV, Google and JMAP series can include extra dates, even
without a pattern. Window reads include them and ordinary occurrence
operations work on them. DELETE excludes the slot but keeps the
inclusion. A nonredundant inclusion suppresses `recurrence` on the
`seriesMaster`. Exclusions alone do not.

A metadata PATCH keeps the dates. Writing `recurrence` replaces the
whole schedule, including clearing all inclusions and exclusions.
Use null to remove the pattern too. Edits on surviving slots remain.
Switching between timed and all-day while keeping inclusions or
exclusions, or moving the start past an inclusion, gives 400.

### Floating times

A floating [CalDAV](caldav.md) event reads in its calendar zone or UTC.
Its civil occurrence ids use `{masterId}_{YYYYMMDDTHHMMSS}` without
`Z`. Metadata changes and occurrence deletions preserve floating time.

Writing `start`, `end`, `isAllDay` or `recurrence` on the event, editing
an occurrence's times or patching an event with mixed floating and
zoned endpoints converts the event to the calendar zone. Exclusions
and edits follow their civil slots. A floating `UNTIL` becomes the
UTC cutoff for the last admitted instant. Occurrence ids acquire the
zoned form. Use the id returned by the write. If slots with edits or
exclusions collide, an edited slot disappears or the targeted slot
lands on another edit, conversion gives 400 `ErrorInvalidRequest`.

## Contacts

Use `[[contact_folder]]` and `[[contact]]` in the
[fixture](../fixture-format.md#contact-folders-and-contacts-optional).
Unlike calendars, contacts require an explicit `is_default = true`
for default-folder operations. The alias `default` is reserved for
that folder. These paths follow the account prefix.

| Request | Behavior |
|---|---|
| `GET /contactFolders` | Direct children of the default folder in declaration order. The default itself is omitted |
| `GET /contactFolders/{id}` | One folder by id or `default` |
| `GET /contactFolders/{id}/childFolders` | Immediate children, empty on a leaf, 404 `ErrorItemNotFound` on an unknown parent |
| `GET /contacts` | Default folder's contacts, empty if there is no default |
| `GET /contactFolders/{id}/contacts` | One folder's contacts |
| `GET /contactFolders/{id}/contacts/{cid}` | Contact in that folder only, otherwise 404 |
| `GET /contacts/{cid}` | Contact in any folder in the account |
| `POST /contacts` or `POST /contactFolders/{id}/contacts` | Create in the default or selected folder, 201 with a `mock-contact-N` contact. Missing folder gives 404 |
| `PATCH /contacts/{cid}` | Sparse update, 200 with the resulting contact |
| `DELETE /contacts/{cid}` | 204 on success, 404 if missing |

A parentless non-default folder reports the default's id as
`parentFolderId`. With no default, parentless folders appear at the
top level without a parent id. Use
[fixture steps](../fixture-format.md#incremental-change-scripts)
to change folder hierarchy or move contacts between folders.

Both ordinary contact lists ignore `$select` and accept exactly one
filter shape, for example `$filter=emailAddresses/any(a:a/address eq 'alice@example.com')`.
Use the same variable on both sides of `:` and whitespace around `eq`.
Double a literal apostrophe. The address comparison ignores case.
An empty, repeated or unsupported filter returns 400 `BadRequest`.

### Contact fields and photos

Live reads and create/PATCH responses include `@odata.etag`.
PATCH and DELETE accept an absent `If-Match`, `*` or that exact weak
tag. A mismatch gives 412 `ErrorPreconditionFailed` without a change.

Use [graph-contacts-model.toml](../../fixtures/graph-contacts-model.toml)
to test how edits preserve details that other protocols can read.
On creation or PATCH, null clears a writable field. Omitted fields
keep their previous values.

- `displayName` and `personalNotes` are strings. Read-only `id`,
  `parentFolderId`, `createdDateTime`, `lastModifiedDateTime` and
  `@odata.*` echoes are ignored on write. Dates appear in UTC when
  known. Changing content or a photo clears the modification date.
- `emailAddresses` replaces the list. Each entry needs a nonempty
  `address` and may have a `name`. The same address keeps its hidden
  label and primary flag. A changed address loses both.
- `mobilePhone` shows the first `mobile` or `cell` number.
  `businessPhones` shows `work` and `business`. `homePhones` shows
  other kinds and any additional mobile numbers. Each written key
  replaces numbers of its corresponding stored kinds. Reusing a
  number can preserve its primary flag and its kind within the same
  bucket, such as a fax in `homePhones`. New numbers use `mobile`,
  `work` or `home`.
- `companyName`, `jobTitle` and `department` edit only the first
  organization. Writing creates it if needed and removes it when
  no fields remain. Later organizations survive.
- `homeAddress`, `businessAddress` and `otherAddress` show the first
  address matching `home`, `work` or `business`, and `other` or no
  label, respectively. Other labels are hidden. Supply `street`
  (lines separated by newlines), `city`, `state`, `postalCode` and
  `countryOrRegion`. An object replaces the structured parts and
  keeps the label and primary flag. Formatted text survives only
  unchanged structure. A new address gets `home`, `work` or `other`.
  An empty object or null removes the matching address.

Wrong types, unsupported non-null top-level or email fields, nonempty
unknown address fields, ambiguous matches for hidden details or
multiple stored addresses matching a written slot give 400
`ErrorInvalidProperty`. Each of emails, phones and addresses can have
at most one primary. A refused write leaves the contact untouched.

Use `/contacts/{id}/photo/$value` separately from contact JSON.

- GET returns inline bytes with their lowercase media type. A missing
  or URI-only photo gives 404 `ImageNotFound`.
- PUT requires `Content-Type: image/jpeg`, a JPEG signature and at
  most 4 MiB. Success gives 200 with an empty body. Invalid uploads
  give 400 `ErrorInvalidImage` without changing the photo. Changed
  bytes advance the contact revision and appear on People, JMAP and
  CardDAV. Repeating the same JPEG is a no-op. There is no photo
  DELETE or photo `If-Match` check.

### Contact delta

Start with `GET /v1.0/me/contacts/delta` for the default folder or
`GET /v1.0/me/contactFolders/{id}/contacts/delta` for one folder.
Use `$deltatoken=latest` for an empty page with a fresh delta link.
Otherwise the first walk pages by ascending contact id. Follow-ups
are unpaged and return full created or updated contacts and removals
for deleted or moved-out contacts.

With [graph-contacts-incremental.lua](../../fixtures/graph-contacts-incremental.lua),
save the initial delta link. POST to `/test/fixture/step` on the
JMAP listener once per step, reading the latest delta link on Graph
after each one. Expect `contact-003` added, `contact-002` updated
and `contact-001` removed.

- The first page pins the starting folder and state. Each page
  continues strictly after the last id served. The first follow-up
  reconciles intervening changes, including inserts behind that
  boundary and rows seen during paging that have since left.
- The bare route follows the default and returns an empty page with
  a delta link when there is none. `/contactFolders/default` needs
  a default to start, including for `latest`, but a valid continuation
  can cross a gap without one. A fixed missing folder gives 404.
- When the default changes, expect rows in the new default and
  removals for ids left behind. An id reissued in the new default
  appears once as a live row.
- Links bind the account, route and resolved folder. An unknown
  continuation, loss of the retained state or a fixture reset gives
  410 `syncStateNotFound`. Combining skip and delta tokens or using
  a nonzero `$skip` gives 400 `InvalidQueryParameter`.

## Master categories

`GET /v1.0/me/outlook/masterCategories` returns the account's
`[[category]]` entries on one page. Each has `id`, `displayName`
and optional `color`. GET by id appends `/{id}`. There is no delta
route. Master categories and individual message keywords are separate.
Deleting a master category leaves message categories alone.

- POST a string `displayName` and optional `color`. Success gives 201
  and a `mock-category-N` id. Supplying an id (even null) or omitting
  the name gives 400 `BadRequest`.
- PATCH by id changes `color` and returns 200. A non-string color
  clears it. Supplying `displayName` gives 400 `BadRequest` and
  changes nothing. Other fields are ignored.
- DELETE by id returns 204. An unknown id gives 404 on individual
  reads, updates and deletes.

Two independent [fixture switches](../fixture-format.md#server-quirks)
apply on both `/me` and `/users/{user}`.

- `quirks.graph.client_category_ids` accepts a nonblank string `id` on
  POST. A collision with a live category in any account gives 409.
  A supplied `mock-category-N` advances the shared counter if N is
  higher. Once the counter reaches the unsigned 64-bit maximum,
  automatic allocation gives 409.
- `quirks.graph.rename_categories` accepts a nonblank string `displayName`
  on PATCH. The next list shows the new name under the same id.
  Message keywords keep their original spelling.

## Profile and directory

`GET /v1.0/me` and `GET /v1.0/users/{user}` return a profile with
the fixture account `id`. `displayName`, `mail` and `userPrincipalName`
all contain the account `name`. `GET /v1.0/users` and
`GET /v1.0/me/users` list these users in fixture order. The global
address list comes from `[[account]]` entries. All four routes
ignore `$select`.

- With neither `$search` nor `$filter`, enumerate the directory.
- `$search` requires one `ConsistencyLevel: eventual` header, including on
  continuations. The supported expression is one or more `"field:term"`
  clauses joined by `OR`, with backslash escaping for quotes and backslashes.
  The search value decodes `%26` after ordinary query decoding, so send
  `%2526` to search for a literal ampersand.
- Searches are case-insensitive. `mail` and `userPrincipalName` match a prefix
  of the full address. `displayName` also matches when each alphanumeric word
  in the term prefixes a word of the account name, in any order.
  `givenName` and `surname` have no fixture value and match no account.
- `$filter` accepts `startswith(displayName,'X')` and `startswith(mail,'X')`
  joined by `or`, with a doubled apostrophe representing one apostrophe.
  Both fields match a case-insensitive prefix of the full address. When both
  query options are present, the row must satisfy both expressions.
- Duplicate search or filter parameters and expressions outside the supported
  syntax return 400 `BadRequest`. A search without the required header returns
  400 `Request_UnsupportedQuery`.
- Directory next links preserve the route and query.

## Groups

Declare `[[group]]` with `members` containing account ids.
`GET /v1.0/groups` lists all groups on one page.
`GET /v1.0/groups/{id}` returns one group or 404 `ResourceNotFound`.
The mock includes `displayName`, `mailEnabled`, `securityEnabled`,
`groupTypes` and any declared `description` and `mail`.

- Append `/members` to a group URL for `#microsoft.graph.user`
  entries. There are no nested groups, so `/transitiveMembers` and
  `/transitiveMembers/microsoft.graph.user` return the same members.
- `GET /v1.0/me/memberOf` and `GET /v1.0/users/{user}/memberOf`
  return groups containing that account. Appending
  `/microsoft.graph.group` preserves the result.

Groups are read-only through Graph. Script `group_create`,
`group_update` or `group_destroy` to change them between reads.
Group changes alone do not advance account delta or trigger push.

## Settings and rules

These endpoints echo changes without storing them. They do not check
that the user or folder exists.

- `GET /v1.0/me/mailboxSettings` or the `/users/{user}` equivalent
  always gives disabled automatic replies. PATCH echoes just the
  submitted `automaticRepliesSetting`, or null if absent.
- `GET /v1.0/me/mailFolders/{folder}/messageRules` always returns an
  empty list. POST echoes the object with 201, adding `mock-rule-1`
  if no id was supplied. On `/{rule}`, GET gives 404, PATCH echoes
  the body and DELETE gives 204. Only the `/me` prefix is served.

## Webhook subscriptions

POST JSON to `/v1.0/subscriptions`. This example assumes a local HTTP
receiver on port 9900 and a fixture with an Inbox.

```json
{
  "resource": "me/mailFolders/inbox/messages",
  "changeType": "created,updated,deleted",
  "notificationUrl": "http://127.0.0.1:9900/changes",
  "clientState": "inbox-test"
}
```

Expect 201 with a generated id and the registration details.
A POST with `?validationToken=...` echoes the token as `text/plain`
with 200 and stores nothing. Creation itself sends no validation probe.

- Use `messages`, `events`, `contacts` or `mailFolders/{folder}/messages`
  after `me/` or `users/{user}/`. Omit `/v1.0` from the resource.
  `mailFolders('inbox')/messages` also works. Folder aliases bind to
  the resolved mailbox at registration. Unknown users or folders give
  404. Unsupported resources give 400. Public-folder resources are
  accepted for exclusion logging only.
- `changeType` defaults to all three values above. Any other type
  gives 400 `ErrorInvalidRequest`. `expirationDateTime` defaults to
  `2100-01-01T00:00:00Z`. Expiration is reported without a timer.
  PATCH `/v1.0/subscriptions/{id}` to renew (200) or DELETE to remove
  (204). Both succeed even for an unknown id.
- Each matching account change queues one asynchronous HTTP POST
  per subscription. The `value` array contains one entry per matching
  item in change order, with `subscriptionId`,
  `subscriptionExpirationDateTime`, `changeType`,
  original `resource`, `resourceData`, `tenantId` and any `clientState`.
  `resourceData` includes `id`, `@odata.type` and the account-specific
  path in `@odata.id`.
- A message move is `updated` account-wide, `deleted` in the source
  folder and `created` in the destination. A draft replacement keeps
  the Graph id. Event and contact subscriptions cover the account.
  CalDAV unlisting reports events as deleted. Edits while hidden are
  silent and restoration reports retained events as created.

Delivery works only over **plain HTTP to loopback**. Use a loopback
IP such as `127.0.0.1` or `[::1]`, or `localhost` (always `127.0.0.1`).
Registration can succeed with an HTTPS URL, another hostname or a
non-loopback IP, but no POST reaches that receiver. The mock does
not follow redirects or retry. On the JMAP
listener inspect `GET /test/push/subscriptions` for registrations,
`GET /test/push/graph` for queued delivery attempts (even if the
receiver failed) and `GET /test/push/graph/excluded` for skipped
public subscriptions. A fixture reset clears all three.

## OneDrive attachment hosting

1. POST to `/v1.0/me/drive/root:/{path}:/createUploadSession`.
   Encode each nonempty path component. Send
   `{"item":{"@microsoft.graph.conflictBehavior":"rename"}}`.
   The setting also works at the top level. Missing or unsupported
   behavior gives 400. A 200 response includes `uploadUrl`, fixed
   `expirationDateTime` and `nextExpectedRanges: ["0-"]`. The session
   does not time out.
2. PUT bytes to the returned URL without a bearer. It uses the bound
   listener address regardless of `Host`. Include
   `Content-Range: bytes 0-2/6` for the first three bytes of a six-byte
   file, for example. Each chunk can be up to 64 MiB.
   Expect 202 with `nextExpectedRanges` until the final chunk, then
   201 with `id`, leaf `name`, `size` and `file.mimeType`
   (`application/octet-stream`). A name collision at completion
   produces `stem 1.ext`, `stem 2.ext` and so on.
3. POST `{"type":"view","scope":"anonymous"}` to
   `/v1.0/me/drive/items/{id}/createLink`. Types `view` and `embed`
   grant read, `edit` grants write. Scope can be `anonymous` (default),
   `organization` or `users`. Expect 201 for a new type/scope pair,
   200 for a repeat, or 404 `itemNotFound` for another account's file.
   The returned `link.webUrl` is synthetic. The mock does not host a
   download at that address.

The first chunk fixes the total. Malformed ranges or incorrect body
lengths give 400. Gaps or conflicting overlaps give 416. Identical
overlaps append only new bytes. A replay acknowledges up to that
chunk's end and repeating the final chunk returns the same item.
DELETE the upload URL to cancel an open session (204). Unknown
sessions and cancellation after completion give 404.

Use `GET /test/cloud/files` on the JMAP listener to inspect files.
`POST /test/fixture/reset` clears sessions and files without reusing
their ids.

## translateExchangeIds

POST to `/v1.0/me/translateExchangeIds` or its named-account
equivalent for [EWS streaming](ews.md#streaming-notifications)
and [cross-store moves](ews.md#moveitem-across-a-mailbox).
Use actual REST ids, including for folders. Try this request with
`graph-search.toml` before any moves.

```json
{"inputIds":["m1","mbx-inbox"],"sourceIdType":"restId","targetIdType":"ewsId"}
```

The first `targetId` is `ews.6d31`. Reverse the two types to translate
back. Send only these two type pairs and at most 1000 strings in
`inputIds`. Invalid requests give 400 `invalidRequest`.
Each `value` entry has `sourceId` and either `targetId` or
`errorDetails.code` of `ErrorInvalidIdMalformed`, in input order.
A missing or foreign id fails only that entry.

- A folder or unmoved message uses `ews.` plus the lowercase hex of
  its UTF-8 REST id. Public ids cannot start with `ews.`.
- A committed move from one single-folder placement to another in
  the same account appends `.1`, then `.2` and so on, even when moving
  back or without a subscription. Same-folder writes, changes involving
  multiple memberships and refused moves leave the count unchanged.
  It follows the Graph id across draft edits and scripted reuse in
  the same account. Fixture reset restores the baseline.
- Only the latest message handle translates. If a folder shares its
  REST id, forward translation selects the message. The base handle
  still works as a folder id and translates back as the folder after
  the message moves. Suffixed handles identify messages only.

With [`quirks.ews.stable_move_ids`](../fixture-format.md#server-quirks)
enabled, moves within an account leave the message at its base handle
in both translation directions. A suffixed message handle fails.

## Lua hooks and request logging

See [Graph commands and request fields](../lua.md#graph-commands)
for the supported `on("graph", command, fn)` hooks. Return nil for
normal processing or `{status = "BadRequest", message = "scripted"}`
for a Graph error. Tagged errors give 400 except for
`Authorization_RequestDenied` on `list_users` (403). A callback
execution failure gives 500 `ErrorInternalServerError`.

- `list_users` runs before query validation on both directory routes.
  Inspect `req.search`, `req.filter` and `req.consistency_level` to
  reject advanced search while allowing a filter fallback.
- Message GET, PATCH, move and both delete forms share their
  respective `get_message`, `patch_message`, `move_message` and
  `delete_message` hooks and `call_index` across direct and batch
  requests. They receive decoded `req.message_id` after account
  selection and before message lookup. A refusal affects one item.
- `list_events` covers ordinary event lists and window reads.
  `get_calendar` has no `req.calendar` on the singular route.
  `delta_contacts` receives `req.folder = "default"` on the bare route.

The [request log](../request-log.md) records one HTTP request per
batch. Bearer refusals skip the request log. Event and master category
writes can add detail rows before the outcome is known. For an RSVP,
`detail.response` describes the requested answer even when the event
lookup later returns 404. Check the response or read the resource back
to confirm a write.
