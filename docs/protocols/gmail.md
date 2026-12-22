# Gmail and Drive uploads

Use the `GMAIL` port from the readiness file (`--gmail-port`).
The mail base is `http://127.0.0.1:<GMAIL>/gmail/v1/users/me`. Short
paths such as `/drafts` below are relative to that base. [Drive
uploads](#drive-attachment-hosting) use the same host and port with
their own paths. [People](people.md) and [Calendar](gcal.md) run on
separate listeners.

Send JSON with `Content-Type: application/json`. A recognized bearer
token selects its account. Missing or unknown tokens fall back to the
primary account unless `[oauth] enforce = true` requires a valid
[bearer token](oauth.md). Gmail errors carry `error.code`,
`error.message` and `error.errors[0].reason`. Unknown paths return
404 `notFound`. Use [Lua hooks](#lua-hooks) to stage rate limits.

Keep JSON bodies (including encoded mail) within 2 MiB and individual
Drive upload chunks within 64 MiB. Larger bodies can return 413
before the handler runs.
Malformed JSON and missing JSON content types on required JSON routes
can give bare 400 and 415 responses respectively. An unsupported method
on a known path returns 405 with `Allow`.

## Sync an account

1. Fetch `/profile` and save the account's `historyId`. Fetch `/labels`
   for the mapping from ids to names.
2. Page through `/messages?includeSpamTrash=true` for a complete
   inventory, or use `/threads` to group by conversation. Fetch full
   messages or threads by id. The lists are live, so keep the fixture
   stable while paging for a repeatable inventory.
3. Apply [history](#history-incremental-sync) since the saved checkpoint.
   Save the response's top-level `historyId` even if `history` is empty.
   If the cursor expires, restart at the profile.
4. Optionally [register a watch](#push-notifications). Use notifications
   to trigger another history read from the last processed checkpoint.

For move, draft and send tests, declare the corresponding
[mailbox roles](../fixture-format.md#mailboxes). A system label can
appear in `/labels` even when a write using it would fail.

## Read mail

### Profile

```
GET /gmail/v1/users/me/profile
```

```json
{
  "emailAddress": "alice@example.com",
  "messagesTotal": 42,
  "threadsTotal": 40,
  "historyId": "1"
}
```

Totals include Spam and Trash. `historyId` is a decimal string.

### Labels

```
GET /gmail/v1/users/me/labels
```

`labels[]` includes all system labels, even without a matching
fixture mailbox, followed by user labels. Each entry carries `id`,
`name`, `type` (`system` or `user`), `messageListVisibility: "show"`,
`labelListVisibility: "labelShow"`, `messagesTotal`, `messagesUnread`,
`threadsTotal` and `threadsUnread`. A thread counts as unread for a
label if an unread message in that thread carries the label. User
labels can also have `color`. See [label semantics](#label-semantics).

### Thread list

```
GET /gmail/v1/users/me/threads
    ?includeSpamTrash=true&maxResults=1
```

- `includeSpamTrash` accepts `true` or `false`. Other values return 400
  `invalidArgument`. See "Spam and Trash in the list base".
- `q` filters the list using the grammar under "Search (`q`)".
- `labelIds`: repeat to require all listed label IDs on one matching
  message. A display name goes in a `label:` operand in `q`.
- `maxResults`: page size, default 100, clamped to 1..500.
- `pageToken`: opaque continuation cursor.

```json
{
  "threads": [{"id": "t1", "snippet": "Hello", "historyId": "1"}],
  "nextPageToken": "t.1",
  "resultSizeEstimate": 42
}
```

Both lists sort newest first with lexicographic id as the tiebreaker.
`resultSizeEstimate` counts all matching rows. Repeat the query with
`pageToken` set to `nextPageToken` until that key is absent. The token
is `t.<offset>` into the current list. Malformed tokens restart at zero,
out-of-range offsets yield an empty page and an unparseable `maxResults`
uses the default.

#### Spam and Trash in the list base

Both list routes select from one base, before `q`, counting and paging.
`includeSpamTrash=true` admits every message. Absent or `false`, a message
carrying `SPAM` or `TRASH` is left out unless the query opens that label:
a positive `in:spam` / `in:trash` (or a `label:` resolving to `SPAM` /
`TRASH`) opens that one, a positive `in:anywhere` opens both. Positive
means under an even number of negations (`-in:spam` opens nothing,
`-(-in:spam)` opens Spam). The opening is query-wide, a mock rule: once
Spam is opened a Spam message may match through any branch, while
`in:spam OR subject:x` still leaves Trash closed. A message carrying both
labels is admitted only when both are opened. A thread is listed when one
of its base messages matches `q`, and its snippet and sort key come from
its base messages only, so a hidden Trash reply neither supplies the
snippet nor moves the thread up the page.

### Thread fetch

```
GET /gmail/v1/users/me/threads/{threadId}?format=full
```

The response has `id`, account `historyId`, the latest snippet and
`messages[]` in oldest-first order. Fetch includes **all live messages**
in the thread, even those hidden from a list by Spam, Trash or a search.
`format` is ignored here. A missing thread returns 404 `notFound`.

### Message list

```
GET /gmail/v1/users/me/messages
    ?includeSpamTrash=true&maxResults=1
```

```json
{
  "messages": [{"id": "m1", "threadId": "t1"}],
  "nextPageToken": "t.1",
  "resultSizeEstimate": 42
}
```

The parameters, order and paging rules are the same as for [threads](#thread-list).

### Search (`q`)

For example, `GET /messages?q=from%3Aada%40example.test+has%3Aattachment`
finds messages from `ada@example.test` with attachments. Omit `q` for
an unfiltered list. An empty, whitespace-only or unsupported query gives
400 `invalidQuery`. Filtering happens before counting and paging.

Adjacent terms mean AND. Uppercase `OR` binds more tightly, so
`a b OR c` means `a AND (b OR c)`. Lowercase `or` is a word. Group
with parentheses and negate terms or groups with `-`. Quoted values
accept `\"` and `\\` escapes. Explicit `AND`, `{...}`, `+word` and
field groups such as `subject:(a b)` are refused.

| Term | Match |
|---|---|
| `from:`, `to:` | Address or display name. `to:` includes Cc and Bcc. A bare mailbox address uses ASCII case-insensitive equality. |
| `subject:`, `filename:` | Subject or an attachment name. `filename:pdf` matches `q3.pdf`. |
| Bare text | Sender, recipients, subject, body or attachment names |
| `has:attachment` | Fixture `has_attachment` flag |
| `in:` | `inbox`, `sent`, `drafts`, `trash`, `spam` or `anywhere` |
| `label:` | Case-insensitive display name. Exact folded names take precedence over matches replacing spaces and `/` with `-`. |
| `after:`, `before:` | Inclusive lower and exclusive upper bounds on `internalDate`. Use Unix seconds or `YYYY/M/D` at UTC midnight. |
| `larger:`, `smaller:` | Strict comparison with `sizeEstimate` in bytes. Optional `K` and `M` suffixes are case-insensitive and use powers of 1024. |

Leave `has:`, `in:`, dates and sizes unquoted. Quote display names
containing punctuation, operator text or non-ASCII characters, for
example `label:"{OR}:e"`. Use `labelIds` for opaque ids.

Text matches case-insensitive whole words in adjacent order within one
field value. For structured mail the search checks plain text and HTML
text separately, removing tags and decoding supported entities. For
mail stored as raw bytes, even parsed MIME, it searches the raw block
as lossy UTF-8. A match on decoded body text is therefore not guaranteed.

A listed thread needs one eligible message matching the entire query
and every `labelIds` value. Its snippet and sort time can come from
a different eligible message in the thread.

Two independent [server quirks](../fixture-format.md#server-quirks)
under `[quirks.gmail]` affect both message and thread lists.

- `search_by_label_id = true` makes `label:` try an exact, case-sensitive
  id from the account's label list before matching display names.
  If one label is named `Label_9` and another has id `Label_9`,
  `label:Label_9` selects the latter. Quoting the operand has the same
  effect. A different spelling falls back to display-name matching.
- `ignore_label_ids = true` ignores all `labelIds` query parameters.
  The account, Spam and Trash rules and `q` still apply. Check the labels
  on fetched messages before assigning them to the selected folder.
  Watch filters and label writes are unchanged.

### Message fetch

```
GET /gmail/v1/users/me/messages/{messageId}?format=metadata|full|minimal|raw
```

Only `raw` changes the response. `metadata`, `minimal`, unknown formats
and the default `full` all return the [full payload](#message-model). `raw`
drops `payload` and emits a top-level base64url `raw` field carrying the
assembled RFC 822 bytes (the same bytes IMAP `BODY[]` and Graph `$value`
serve). An unknown id is 404 `notFound`.

### Attachment fetch

```
GET /gmail/v1/users/me/messages/{messageId}/attachments/{attachmentId}
```

Returns `{ "data": "<base64url>", "size": <int> }`. An unknown message or
attachment id is 404.

## History (incremental sync)

```
GET /gmail/v1/users/me/history
    ?startHistoryId=1&historyTypes=labelAdded&historyTypes=labelRemoved
```

For example, marking a message read can return the following. Empty
change arrays within a record are omitted.

```json
{
  "history": [{
    "id": "2",
    "labelsRemoved": [
      {"message": {"id": "m1", "threadId": "t1"}, "labelIds": ["UNREAD"]}
    ]
  }],
  "historyId": "2"
}
```

A fresh fixture starts at `historyId` `"1"`. Each change to account
state advances that account's id by one. A poll returns records newer
than `startHistoryId`. Changes from other protocols appear too.

| Record field | Meaning |
|---|---|
| `messagesAdded` | Each `message` is a full snapshot including its initial labels and the record's history id. |
| `messagesDeleted` | Each `message` has just the id and thread id at deletion. |
| `labelsAdded`, `labelsRemoved` | Each entry has `message` with id and thread id at the change, plus the exact `labelIds` added or removed. |

Label changes are per message. A mailbox role change can relabel its
members. New and deleted messages have no separate label changes.
A multi-operation fixture step reports the net label change for each
surviving message. An addition captures the message at the end of the
step or just before deletion if deleted within the step. Later polls
return that snapshot. If the step reuses an id across accounts, each
account sees only its own additions or deletions.

When a step deletes and recreates an id, the deletion precedes the
new addition in separate records with **the same record id**. Process
all records in order. Resume from the top-level `historyId`.

### History cursor rules

- A `startHistoryId` the retained log cannot answer, or one past the
  current id (never issued), is 404 mentioning `historyId`.
- Equal to the current id: empty `history[]` with the current id.
- Present but not a number: `400 invalidArgument`. Omitted or `0` means
  from the seed.
- Repeat `historyTypes` to select `messageAdded`, `messageDeleted`,
  `labelAdded` or `labelRemoved`. Omit it to keep all four. An unknown value is
  `400 invalidArgument`.
- Changes to calendars, contacts, sending identities and Graph master
  categories can advance the account checkpoint without a record.
  Filtering can also leave gaps in the record ids. Only eviction of
  mail changes invalidates an older cursor.
- `history.list` ignores `maxResults` and `pageToken` and returns all
  matching changes without `nextPageToken`.

A message's own `historyId` tracks its last email or label change,
or `"1"` for untouched fixture mail. It survives change-log eviction.
Profile and thread envelopes report the account checkpoint instead.

An opted-in stale-inventory window can surface a retired message id in
`messages.list` and its contribution to `threads.list`. Single-message and
thread reads resolve live mail. A held inventory request can depend on this
history response including the announced record after `historyTypes`
filtering. See
[fixture change triggers](../fixture-format.md#request-ordered-change-triggers-optional).

## Push notifications

```
POST /gmail/v1/users/me/watch   { topicName, labelIds, labelFilterBehavior }
POST /gmail/v1/users/me/stop
```

Send a JSON object, for example `{"labelIds":["INBOX"]}`. A nonempty body
without a Content-Type header gets 415; an empty request uses defaults.
`watch` registers a Cloud Pub/Sub watch for the bearer's account and
returns `{ "historyId": "<string>", "expiration": "<unix-ms-string>" }`
with fixed expiration `"4102444800000"`. There is one watch per account. Each
successful registration or renewal immediately publishes a notification
with the account email address and the same history checkpoint. `stop`
cancels it with 204.

With a nonempty `labelIds` list, the default `include` behavior publishes
if any message change overlaps the list. `exclude` publishes if any
message change has no overlap, so a transition with both excluded and
eligible changes still publishes once. The mock matches additions using
the added message's labels, deletions using the retired message's labels,
and label changes using the union of the message's before and after
labels. An empty or omitted list accepts all Gmail history changes.
`labelFilterBehavior` takes precedence over the legacy `labelFilterAction`.
Only `"exclude"` selects exclusion. The default topic is
`projects/saehrimnir/topics/mock`.

For [server quirks](../fixture-format.md#server-quirks) under
`[quirks.gmail]`, set `silent_watch = true` to suppress the registration
and renewal notification. Set `unfiltered_watch = true` to store the
label filter but ignore it during delivery. Neither changes history.

A state advance publishes to a watching account only when that account's
own transition carries Gmail history (a message added or deleted, or a
label change), so a calendar-, contact- or identity-only step moves
`historyId` but sends nothing. Each notification from a state advance has
a corresponding `history.list` record. Decode `message.data` as padded
standard base64 to get
`{"emailAddress":"alice@example.com","historyId":2}`. Here the history
id is a **number**. The mock retains envelopes in memory and can POST
them to a registered endpoint, which must be a plain HTTP loopback
address. Any other endpoint can be registered but receives nothing. On the **JMAP listener**, use `GET` or
`DELETE` on `/test/gmail/pubsub/messages` to inspect or clear the list. See the
[control plane](../orchestration.md) for `push-endpoint` and `publish`
(inject a notification without changing mail).

## Modify and delete mail

```
POST   /gmail/v1/users/me/messages/{id}/modify
POST   /gmail/v1/users/me/threads/{id}/modify
DELETE /gmail/v1/users/me/threads/{id}
POST   /gmail/v1/users/me/messages/batchModify
POST   /gmail/v1/users/me/messages/batchDelete
```

For a move, explicitly remove the old labels. For example, send this
to `/messages/batchModify` to move two messages from Inbox to Trash.

```json
{"ids":["m1","m2"],"addLabelIds":["TRASH"],"removeLabelIds":["INBOX"]}
```

Omit `ids` for message or thread modify. Both return 200 with the
updated Message or a thread containing `id`, `historyId` and `messages`.
Batch modify returns 204. To delete permanently, use `batchDelete`
with just `{"ids":["m1"]}` or DELETE the entire thread. Both return
204 with no body. A missing thread gives 404 `notFound`. There is no
single-message DELETE or separate trash action.

The `batch_delete` Lua hook can return status `"403"` before mutation.
The error reason defaults to `forbidden` and can be set explicitly,
for example to `insufficientPermissions` or `domainPolicy`.

### Combined add-and-remove

A move adds the destination label and removes the old ones in one
request. Adding a label alone keeps the other memberships. Additions
apply first, so a label in both arrays ends up removed. For example,
to restore a message to Inbox, add `INBOX` and remove `SPAM` and
`TRASH` in the same request.

### Archive and missing mailbox roles

To archive, remove `INBOX` without adding a destination. All Mail
has no label. If the patch would leave the message in no mailbox,
the mock files it in the account's `role = "archive"` mailbox, which
contributes no label. Other mailbox memberships can keep the message
filed without this fallback.

The entire modify request fails with 400 `invalidArgument` if it
needs an archive mailbox that the account lacks or tries to add
`INBOX`, `TRASH`, `SPAM` or `IMPORTANT` without the corresponding
[role mailbox](#label-semantics). Even `IMPORTANT` requires a mailbox.

### Batch errors and limits

- Message and thread modify accept up to 100 `addLabelIds` and 100
  `removeLabelIds` separately. `batchModify` accepts up to 1000 `ids`.
  Duplicates count toward limits but each message changes at most once.
  After the Lua hook, an oversized array gives 400 `invalidArgument`
  with the field and maximum in `error.message`.
- Thread and batch modify validate every target before making changes.
  If any message needs a missing mailbox, none change. Repeating a
  patch that leaves all memberships and flags unchanged adds no history.
- `batchModify` checks shared label operands before resolving message
  ids. An id absent from this account fails the entire request with
  404 `notFound`. To test retry logic, mix live and absent ids, then
  retry with just the live ones. `batchDelete` skips absent ids and
  returns 204 after deleting the live ones.

### Label ids a client may write

Every id in both `addLabelIds` and `removeLabelIds` must be writable, else
the whole request is `400 invalidArgument` ("Invalid label: ..."):

- the system labels `INBOX`, `TRASH`, `SPAM`, `UNREAD`, `STARRED`,
  `IMPORTANT` and the five categories (see "Categories");
- any `Label_<x>` naming an existing user label of the account.

`SENT` and `DRAFT` are refused (read-only projections of a message's
structure). Unknown ids (`Labl_work`) and misspelt user-label suffixes
(`Label_wrok`) are refused: a new label is made with `labels.create`. A
user label stays writable after its last carrier loses it. The arrays must
be arrays of strings (absent or `null` is empty); a non-string entry is a
400.

Adding a user label the message already carries is a no-op; removing one
clears every backing that projects it (see "User labels").

Adding a category replaces the message's current category; with several
category ids in `addLabelIds` the last wins. Removals run after additions
and clear the category only if it matches. A replacement reports the old id
in `labelsRemoved` and the new in `labelsAdded`, subject to `historyTypes`.

Thread and batch modify produce one history record per changed message.
That keeps a whole-thread change distinguishable from a single-message one.

[gmail-bulk-move.lua](../../fixtures/gmail-bulk-move.lua) stages
the mailbox roles for moves. [gmail-threads.lua](../../fixtures/gmail-threads.lua)
includes mail in Junk for testing removal of `SPAM`.

## Sending and settings

### SendAs and signatures

```
GET   /gmail/v1/users/me/settings/sendAs
GET   /gmail/v1/users/me/settings/sendAs/{email}
PATCH /gmail/v1/users/me/settings/sendAs/{email}
```

The fixture's [sending identities](../fixture-format.md#sending-identities-optional)
also appear as JMAP identities. `sendAs[]` always includes the account
address as primary and, unless another default is declared, default.
Use the exact `sendAsEmail` spelling returned by the list. Changing
case or adding quotes can give 404 even for the same mailbox.

PATCH returns the updated identity. Omitted fields are unchanged.

- `displayName`, `replyToAddress` and `signature` take strings.
  `null` or an empty string clears the field. Echoing the first reply
  address preserves a longer JMAP `replyTo` list. A different value
  replaces it. Changes to these fields advance `historyId` without a
  mail history record.
- `isDefault`, `treatAsAlias` and `isPrimary` take booleans. Making one
  address default clears the flag on all others. `isDefault: false`
  and `isPrimary` have no effect. Flag changes alone leave `historyId`
  unchanged.
- Wrong field types and non-object bodies give 400 `invalidArgument`
  without applying changes. Unknown keys are ignored. The parsed body
  and target appear in an additional [request row](../request-log.md#gmail).

### Sending and thread ids

`POST /messages/send` takes `{"raw":"<base64url RFC 822>"}` and an
optional `threadId`. It returns 200 with a new, read Message in the
`sent` mailbox, or 404 `notFound` if the account lacks that role.
It does not deliver to recipient inboxes. Standard base64 and folded
input also work here. Unlike drafts, direct send checks the encoding
but does not require the decoded message to parse. Without `threadId`
the new message starts its own thread. An explicit
thread id is an opaque non-empty string; send and draft writes reject an
empty or non-string `threadId` with 400 `invalidArgument`.

### Drafts

`POST /drafts` takes `{"message":{"raw":"<base64url RFC 822>"}}`.
The only other message field allowed is `threadId`. Draft writes
require nonempty, parseable mail and accept padded or unpadded base64url.
Unknown fields return 400. Save the returned draft `id` separately from
`message.id`. Only a created draft has a handle. Fixture mail with
`DRAFT` can be listed through `/messages` but there is no GET `/drafts`.
A handle resolves only while its message is live in the account and
still has the `DRAFT` label.

- `GET /drafts/{id}?format=full` includes the structured MIME payload;
  `format=raw` returns the original bytes as base64url.
- `PUT /drafts/{id}` replaces the message under the same handle. The
  replacement inherits the old thread when `threadId` is omitted.
  Replaying the current bytes and thread when filed only in Drafts returns the
  existing message.
- `DELETE /drafts/{id}` retires the draft, 204.
- `POST /drafts/send` takes the draft `id` and optionally a replacement
  `message`, retires the draft and returns a new message filed in Sent.
  A refused send leaves the draft readable under its original handle.

Create and update require a Drafts-role mailbox. Send requires a
Sent-role mailbox and returns the new Message directly. A missing
mailbox gives 404 `notFound`. Each replacement or send records the old
message's deletion and the new message's creation in one account transition.

### Filters and vacation

`GET /settings/filters` returns the account's `filter` array. `POST
/settings/filters` stores `criteria` and `action` and returns them with a
deterministic id (`mock-filter-<n>`); action label ids follow the
writable-label rules above, and criteria / action keys outside Gmail's
filter vocabulary are 400 `invalidArgument`. Criteria query strings are
stored and returned verbatim, including legacy `label:<id>` text.
`DELETE /settings/filters/{id}` is 204, or 404 for an unknown id in that
account. `GET /settings/vacation` starts with `enableAutoReply: false`;
`PUT /settings/vacation` validates and replaces the settings object. These
model settings persistence only: delivery filters and automatic replies
are not applied. Settings writes leave mail history unchanged. Deleting a
label leaves stored filter actions naming it as written. Fixture reset
restores draft handles, filters and vacation to their initial state.

Both `criteria` and `action` must be objects. Unsupported keys and
incorrect types give 400 `invalidArgument`.

| Object | Accepted fields |
|---|---|
| `criteria` | Strings `from`, `to`, `subject`, `query`, `negatedQuery`. Booleans `hasAttachment`, `excludeChats`. Supply unsigned integer `size` together with `sizeComparison` (`smaller` or `larger`). |
| `action` | Writable label arrays `addLabelIds`, `removeLabelIds` and string `forward` |
| Vacation | Booleans `enableAutoReply`, `restrictToContacts`, `restrictToDomain`. Strings `responseSubject`, `responseBodyPlainText`, `responseBodyHtml`. Send `startTime` and `endTime` as unsigned decimal strings. |

## Lua hooks

In [Lua scenarios](../lua.md), use `on("gmail", command, fn)` to override an operation before it
changes mail. Request decoding and some checks, including the draft
send id and modify array types, can fail before the hook runs.
A quoted 4xx or 5xx code selects the HTTP status. Default reasons
are `authError` (401), `forbidden` (403), `notFound` (404), `conflict`
(409), `rateLimitExceeded` (429), `badRequest` (other 4xx) and
`backendError` (5xx). Any other status string gives HTTP 400 with
that string as the default reason. The optional Gmail-only `reason` sets
`errors[0].reason` independently. Omit it or use `nil` to keep the default.
A non-blank UTF-8 string is emitted verbatim. Anything else (non-string, empty or
whitespace-only, invalid UTF-8) returns HTTP 500 `internalError` before the
operation runs, with a stderr diagnostic naming the hook. A callback
execution failure also returns 500 `internalError`; see
[Lua callback execution failures](../fixture-format.md#lua-callback-execution-failures).
Co-mounted Drive hosting is not hooked.

- Reads: `profile`, `list_labels`, `list_threads`, `get_thread` (`req.thread_id`),
  `list_messages`, `get_message` (`req.message_id`), `history`,
  `get_attachment` (`req.message_id`, `req.attachment_id`), `get_draft`
  (`req.draft_id`), `list_filters`, `get_vacation`.
- `send_as`: one command for the SendAs list, get and PATCH, consulted
  before the PATCH body is decoded. GET by address and PATCH provide
  `req.send_as_email`. The list supplies no request fields.
- Every other write carries `req.account_id` (the bearer's account) and
  the request's targets: `modify_message` (`message_id`), `modify_thread` /
  `delete_thread` (`thread_id`), `batch_modify` / `batch_delete` (`ids`),
  the modify forms also `add_label_ids` / `remove_label_ids` (arrays as
  sent, after body validation), `send_message` (`thread_id`, empty when
  absent), `create_label`, `patch_label` / `delete_label` (`label_id`),
  `watch`, `stop`, `create_draft`, `update_draft`, `delete_draft`,
  `send_draft` (`draft_id` where the request names one), `create_filter`,
  `delete_filter` (`filter_id`) and `update_vacation`.

## Message model

A Message includes `id`, `threadId`, a sorted `labelIds` array,
`snippet`, `historyId`, `internalDate`, `sizeEstimate` and either
`payload` or `raw`. Both `historyId` and `internalDate` (Unix
milliseconds) are decimal strings.

- `sizeEstimate` counts UTF-8 bytes of plain text plus HTML for
  structured mail. It excludes headers and attachments. For mail
  stored as raw bytes it counts the entire block. Search uses this
  same value for `larger:` and `smaller:`.
- `snippet` takes up to 100 characters of plain text, falling back
  to HTML source. An unparsed raw block uses lossy UTF-8 for the
  message snippet. Thread snippets use the stored text or HTML.

### MIME payload tree

Each part has `partId`, `mimeType`, `filename`, `headers` (an array of
`name` and `value` pairs) and `body`. The root id is `""`. Children
are numbered `"0"`, `"1"` and so on, with nested ids like `"0.1"`.

| Part | Example `body` | How to read |
|---|---|---|
| Multipart | `{"size":0}` | Walk the sibling `parts[]` array |
| Text | `{"size":5,"data":"SGVsbG8"}` | Decode unpadded base64url |
| Attachment | `{"size":42,"attachmentId":"a1"}` | Fetch by message id and blob id |

Structured mail with one body uses a `text/plain` or `text/html` root.
With both, `multipart/alternative` holds plain text first and HTML
second. Attachments add a `multipart/mixed` root holding that body
followed by one leaf per attachment.

[Parsed RFC 822 mail](../fixture-format.md#parsed-rfc-822-messages)
exposes the parsed headers, MIME tree and decoded parts. The
[raw-bytes escape hatch](../fixture-format.md#cross-protocol-raw-bytes-escape-hatch)
instead produces a single `text/plain` leaf containing the entire block.
Use `format=raw` on a message GET to retrieve the RFC 822 bytes.

## Label semantics

| mailbox role | label |
|---|---|
| inbox | `INBOX` |
| sent | `SENT` |
| drafts | `DRAFT` |
| trash | `TRASH` |
| junk | `SPAM` |
| important | `IMPORTANT` |
| archive | none (Gmail's "archive" means "no INBOX") |

- A roleless mailbox gives a user label `Label_<mb-id>`.
- System keywords ignore ASCII case. A message without `$seen` gets
  `UNREAD`. The keywords `$flagged` and `$draft` add `STARRED` and
  `DRAFT` respectively.
- A non-empty keyword that does not start with `$` gives the user label
  `Label_<keyword>` with its original spelling.

### Categories

`labels.list` always includes `CATEGORY_PERSONAL`, `CATEGORY_SOCIAL`,
`CATEGORY_PROMOTIONS`, `CATEGORY_UPDATES` and `CATEGORY_FORUMS`, each with
its id as name and type `system`. A message carries at most one category,
via the fixture's optional `gmail_category`. Category membership counts
toward label counts and filters but is independent of mailbox membership
and keywords, so category-only writes produce no JMAP email change or IMAP
flag change.

### User labels

- `POST /labels` requires a nonempty string `name` and accepts `color`.
- `PATCH /labels/{id}` accepts `name` and `color`. Both writes return
  200 with the label. On PATCH, omit `color` to keep it or send
  `"color": null` to clear it.
- To set a color, supply both `textColor` and `backgroundColor` as
  strings inside `color`. An incomplete pair or a wrong type returns
  400 `invalidArgument`. The server rejects the whole request, including
  any rename.
- `DELETE /labels/{id}` returns 204. PATCH and DELETE return 404 for
  unknown ids and system labels.

With `drop_invalid_colors = true` under `[quirks.gmail]`, an incomplete
or wrongly typed color acts like `null`. An otherwise valid POST creates
an uncolored label and PATCH clears the old color while applying a valid
rename. Omitting `color` on PATCH still preserves it. Check `labels.list`
to see what was stored.

The wire id `Label_<x>` is a function of the suffix `<x>`, backed by a
roleless mailbox `<x>` of the account and/or the raw keyword `<x>` on its
messages. The account has one user label per id whatever backs it:

- It exists while a live roleless mailbox backs it or its keyword is
  registered. Registration is durable: an IMAP or JMAP keyword write
  registers the label too, and the label outlives its last carrier, as in
  real Gmail. Only `labels.delete` clears it. Retired and stale-inventory
  messages never register one.
- `labels.list` lists each once: roleless mailboxes in fixture order, then
  keyword-only labels by suffix. A mailbox-backed label's name joins its
  ancestor and leaf names with `/`, so two branches can list `A/X` and
  `B/X`. Keyword-only names come from `labels.patch` or the suffix. Label
  `color` round-trips through `labels.list`.
- `labels.create` makes a roleless mailbox with a minted id
  (`Label_mock-mailbox-<n>`) that collides with no mailbox ever issued and
  no registered keyword; ids are never reissued after a delete. For a
  slash-qualified name, the deepest existing roleless mailbox with an
  exact matching prefix becomes the parent and the remaining segments form
  the leaf name.
- `labels.patch` uses the same qualified names to rename or move a
  mailbox-backed label; its children follow and keep their ids. A
  keyword-only label stores its own name. A write conflicting with the
  shared mailbox tree is `400 invalidArgument` before names or colors are
  stored. Color and a keyword label's name are metadata, recorded in no
  history.

### Deleting a user label

`DELETE /gmail/v1/users/me/labels/Label_<x>` removes the label and keeps
every message:

- Every message projecting the label, through either backing, has it
  stripped by the same plan the `modify` endpoints use, so `history.list`
  reports one `labelsRemoved` per message. A message left with no
  container lands in All Mail (the `role = "archive"` mailbox).
- If any message would be left with no container and the account declares
  no archive mailbox, the whole delete is refused with the modify paths'
  `400 invalidArgument` before anything changes. This is a
  fixture-model limitation, not Gmail behaviour.
- The keyword registration, name and color go. A later write putting
  keyword `<x>` on a message registers `Label_<x>` again: writing the
  keyword is applying that label.
- When a roleless mailbox backs the label, child labels survive,
  re-parented to the deleted label's parent, and the mailbox goes with its
  ACL grants. A role-bearing mailbox never backs a user label. If
  promoting the children would conflict with the shared mailbox tree, the
  delete is `400 invalidArgument` before anything is removed.

## Drive attachment hosting

Use the Gmail origin for these URLs. Opening a session, reading file
metadata and setting permissions follow the normal account and bearer
rules. The session URI itself authorizes upload and cancellation even
with OAuth enforcement enabled.

- `POST /upload/drive/v3/files?uploadType=resumable` requires the literal
  `uploadType=resumable` query parameter and JSON with a string `name`.
  Optional `mimeType` overrides `X-Upload-Content-Type`, defaulting to
  `application/octet-stream`. Optional `X-Upload-Content-Length` must
  be positive. Success returns 200 with `Location` set to
  `{listener base}/upload/drive/v3/files/session/upload-N`. The base
  comes from the listener's bound address, regardless of `Host`.
- `PUT {session}` with `Content-Range: bytes a-b/total` (no bearer: the URI
  is the credential): `308` with `Range: bytes=0-N` and no `Location` until
  the last byte, then 200 `{ kind, id: "gdrive-file-N", name, mimeType }`.
  The total must be consistent and match
  `X-Upload-Content-Length` if supplied. Upload
  gaps, differing overlaps and body lengths that disagree with the range
  return 400. A chunk is acknowledged at most to its own end. Replaying
  the final chunk returns the same file.
- `DELETE {session}` cancels a live session with Google's `499`; an
  unknown or committed session is 404.
- `POST /drive/v3/files/{id}/permissions` `{ role: reader |
  commenter | writer, type: anyone | domain (+domain) | user / group
  (+emailAddress) }` returns 200 `{ kind, id }` and records the permission
  on the file. Repeating an identical permission returns the same id.
- `GET /drive/v3/files/{id}` (`fields` ignored) returns the file
  with `webViewLink` on the listener base. The link is for testing link generation.
  The mock does not serve a Drive viewer. A file of another account is
  404.

Uploads are process-volatile, listed on `GET /test/cloud/files`, and
cleared by `POST /test/fixture/reset` (id counters never rewind).
Both harness routes use the JMAP listener.
