# Ratatoskr's Gmail REST API client surface

The Gmail REST wire contract for mail sync, plus Drive attachment hosting
co-mounted on the same listener (see "Drive attachment hosting"). Handler
internals are in the module docs of `src/gmail/mail.rs`.

## Connection / transport

- Real base URL: `https://www.googleapis.com/gmail/v1/users/me`. The mock
  serves `/gmail/v1/users/me/...` over plain HTTP (`--gmail-port`).
- People API is its own listener; see `docs/protocols/people.md`.
- HTTP/1.1, JSON, UTF-8, camelCase keys.
- Bearer auth on every request. The client refreshes on 401; the mock
  returns 401 only under `[oauth] enforce = true` (see
  `docs/protocols/oauth.md`). Reads scope to the bearer's
  account, falling back to the primary account for a missing or unknown
  token.
- The mock never emits 429 on its own and caps no concurrency; a Lua hook
  can stage a 429 (see "Lua hooks").
- Errors use the Google envelope (`error.code`, `error.message`,
  `error.errors[0].reason`). Anything unrouted is a 404 in that envelope.

## Mail-sync endpoints

### Profile

```
GET /gmail/v1/users/me/profile
```

```json
{
  "emailAddress": "alice@example.com",
  "messagesTotal": <int>,
  "threadsTotal": <int>,
  "historyId": "<u64-as-string>"
}
```

`historyId` is the History API cursor; the client stores it after every
cycle.

### Labels

```
GET /gmail/v1/users/me/labels
```

```json
{
  "labels": [
    {
      "id": "INBOX",
      "name": "INBOX",
      "type": "system",
      "messageListVisibility": "show",
      "labelListVisibility": "labelShow",
      "messagesTotal": 42,
      "messagesUnread": 5,
      "threadsTotal": 40,
      "threadsUnread": 3
    },
    { "id": "Label_42", "name": "Newsletters", "type": "user", ... }
  ]
}
```

System labels are always present, whether or not a fixture mailbox carries
the role. The client recognises `INBOX`, `SENT`, `DRAFT`, `TRASH`, `SPAM`,
`IMPORTANT`, `STARRED` and `UNREAD`; any other `type: "user"` label becomes
a user-defined tag. User-label create / patch / delete are under "Label
semantics".

### Thread list

```
GET /gmail/v1/users/me/threads
    ?includeSpamTrash=true&q=<gmail query>&maxResults=100&pageToken=<token>
```

- `includeSpamTrash`: the client sends `true` on every list. Anything
  other than `true` / `false` is 400 `invalidArgument`. See "Spam and
  Trash in the list base".
- `q`: Gmail search query. The client's inventory and history send none;
  its search (thread-shaped on this route, message-shaped on the message
  list) sends the query its encoder builds plus any raw provider query.
  See "Search (`q`)".
- `labelIds`: repeat to require all listed label IDs on one matching
  message. A display name goes in a `label:` operand in `q`.
- `maxResults`: page size, default 100, clamped to 1..500.
- `pageToken`: opaque continuation cursor.

```json
{
  "threads": [{"id": "<thread-id>", "snippet": "...", "historyId": "<u64>"}, ...],
  "nextPageToken": "<opaque>",
  "resultSizeEstimate": 42
}
```

`nextPageToken` is absent on the last page.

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

Returns a thread with nested `messages[]`, each in the "Message model"
shape.

### Message list (message-centric backfill)

```
GET /gmail/v1/users/me/messages
    ?includeSpamTrash=true&q=<gmail query>&maxResults=100&pageToken=<token>
```

The Google client is message-centric: it backfills via `messages.list` and
hydrates each result through `messages.get`.

```json
{
  "messages": [{"id": "<message-id>", "threadId": "<thread-id>"}, ...],
  "nextPageToken": "<opaque>",
  "resultSizeEstimate": 42
}
```

Same parameters and paging as the thread list. Most recent message first,
id-lexicographic tiebreak.

### Search (`q`)

Both list routes evaluate `q`; the full rule set is in the module docs of
`src/gmail/search.rs`. The query is parsed and validated whole before any
message is read; an unmodelled piece is a hard 400 (`reason:
invalidQuery`) whose message names it, never a silent full-list dump.
`resultSizeEstimate` and paging count matches only.

- Grammar: juxtaposition is AND; upper-case `OR` binds tighter than
  juxtaposition, as in Gmail (`a b OR c` is `a AND (b OR c)`);
  parentheses; a leading `-` negates a term or group; quoted values with
  `\"` / `\\` escapes. Refused: `AND`, `{...}`, `+word`, `field:(...)`
  groups, every other operator.
- Operators: `from:` / `to:` (`to:` covers To, Cc and Bcc; a bare mailbox
  address compares equal, anything else is a word phrase), `subject:`,
  `filename:`, a bare term (senders, recipients, subject, body text and
  HTML text, attachment names), `has:attachment`,
  `in:inbox|sent|drafts|trash|spam|anywhere`, `label:` (a case-insensitive display
  name with spaces and `/` optionally written as `-`), `after:`
  (inclusive) / `before:` (exclusive) as Unix seconds or `YYYY/M/D` at UTC
  midnight against `internalDate`, and `larger:` / `smaller:` (`K` / `M`,
  1024-based) against `sizeEstimate`.
- Text matches whole words, case-insensitively, within one field value,
  quoted or not: no prefix matching.
- A thread is listed when one of its messages matches the whole query.

Quote a display name containing punctuation, operator text or non-ASCII
characters, for example `label:"{OR}:e"`. An opaque label ID matches only
if it is also a label's display name. Quoted, non-ASCII and nested name
matching are mock rules whose behavior on live Gmail is unverified.

The client's query encoder emits some shapes ungrouped: an `Or` whose
operand is a multi-term `And` (or a two-sided date range, or the archive
expansion) reads as `a AND (b OR c)`, and a `Body` value is emitted bare,
so a body search for `in:trash` is a folder filter. The mock evaluates the
query as Gmail would.

### Message fetch

```
GET /gmail/v1/users/me/messages/{messageId}?format=metadata|full|minimal|raw
```

`metadata` / `full` / `minimal` all return the "Message model" shape; the
client parses each leniently. `raw` drops `payload` and emits a top-level
base64url `raw` field carrying the assembled RFC 822 bytes (the same bytes
IMAP `BODY[]` and Graph `$value` serve); the client fails the message
without it. Default format is `full`. Unknown id is 404 (`reason:
notFound`).

### Attachment fetch

```
GET /gmail/v1/users/me/messages/{messageId}/attachments/{attachmentId}
```

Returns `{ "data": "<base64url>", "size": <int> }`. An unknown message or
attachment id is 404.

### History (incremental sync)

```
GET /gmail/v1/users/me/history
    ?startHistoryId=<u64>&maxResults=500
    &historyTypes=messageAdded&historyTypes=messageDeleted
    &historyTypes=labelAdded&historyTypes=labelRemoved&pageToken=<opaque>
```

```json
{
  "history": [
    {
      "id": "<u64>",
      "messagesAdded":   [{"message": <GmailMessage>}, ...],
      "messagesDeleted": [{"message": <GmailMessage>}, ...],
      "labelsAdded":     [{"message": <GmailMessage>, "labelIds": [...]}, ...],
      "labelsRemoved":   [{"message": <GmailMessage>, "labelIds": [...]}, ...]
    }
  ],
  "historyId": "<u64>",
  "nextPageToken": "<opaque>"
}
```

The client persists `historyId` between cycles. A 404 on this endpoint (or
an error mentioning `historyId`) triggers a full re-sync.

`historyId` is the account's change counter plus one, so a freshly loaded
fixture reports `1` and each transition of that account advances it by one
(a step touching only another account leaves it alone). Each transition
newer than `startHistoryId` becomes zero or more records:

- A newly observed message lifetime: `messagesAdded` with the full
  `message` (the client reads `labelIds` and treats each as a label
  added).
- A retired lifetime: `messagesDeleted` with the message id and the
  thread id observed for that lifetime.
- A label-set change on a surviving message: `labelsAdded` /
  `labelsRemoved` with the precise `labelIds` that moved, carrying the
  thread id observed when the labels changed. A created or destroyed
  message gets no label record. A mailbox role change relabels its members
  and reports label records only.

Label records are message-scoped, never thread-scoped, which lets a
consumer tell "one message of this thread changed" from "every message
changed". Every protocol's write reports label movement (a Graph send
reports `DRAFT` removed and `SENT` added), and a multi-op change step
reports its net change. A replacement with the same id starts a new
lifetime even if it keeps account and thread.

An add or delete from a change step is logged under the account that owned
that lifetime, even when the step reuses the id in another account. An add
carries the body and labels as observed at the transition boundary (from
retirement, if the lifetime also ended inside the step), and polling later
returns that snapshot.

The client drains each record as every add, then every delete, then label
changes, so one record cannot say "delete X, then add X". A transition is
therefore cut into a new record exactly where an add follows a delete of
the same id, with its label deltas on the last cut. A step that destroys
and recreates an id reads Destroyed, then Created. The cut records share
the transition's id, a deliberate mock exception to Gmail's strictly
increasing record ids: the response `historyId` is the cursor boundary
(the client checkpoints only that), and a nested message `historyId`
inside a cut group is not a resume point. Real Gmail never reissues a
message id, so this is mock-only.

Cursor rules:

- A `startHistoryId` the retained log cannot answer, or one past the
  current id (never issued), is 404 mentioning `historyId`, driving the
  full re-sync.
- Equal to the current id: empty `history[]` with the current id.
- Present but not a number: `400 invalidArgument`. Omitted or `0` means
  from the seed.
- `historyTypes` repeats; each named type keeps its half of a record,
  omitting it keeps all four, and an unrecognised value is
  `400 invalidArgument`.
- Non-mail transitions (category, sending identity, calendar, contact)
  advance `historyId` but produce no record; a record is emitted only if
  it carries a change of a requested type, and `historyId` is monotonic
  but not dense. The top-level `historyId` is always the account head, so
  a page whose records were all filtered still moves the checkpoint.
  Record ids are the transition's own id whatever was filtered around it.
- Evicting non-mail transitions from the bounded log does not invalidate a
  cursor: only a cursor from before an evicted mail change (message added
  or deleted, or a label change) gets the 404.
- `history.list` is not paged: it ignores `maxResults` and `pageToken` and
  returns the whole filtered walk with no `nextPageToken`, which the
  client reads as the final page.

A message body carries the history counter of its last email or Gmail
label change, `1` for an untouched fixture message; the client uses it as
the message's server version. It survives change-log eviction. A mailbox
role change can advance the version of a message whose Gmail labels
changed. Messages embedded in `messagesAdded` carry the record's history
id; the profile and thread envelopes report the account head.

An opted-in stale-inventory window can surface a retired message id in
`messages.list` and its contribution to `threads.list`. Single-message and
thread reads resolve live mail. A held inventory request can depend on this
history handler building the response with the announced record after
`historyTypes` filtering. See
[fixture change triggers](../fixture-format.md#request-ordered-change-triggers-optional).

### Push (watch / Pub/Sub)

```
POST /gmail/v1/users/me/watch   { topicName, labelIds, labelFilterBehavior }
POST /gmail/v1/users/me/stop
```

`watch` registers a Cloud Pub/Sub watch for the bearer's account and
returns `{ "historyId": "<string>", "expiration": "<unix-ms-string>" }`
(a fixed far-future expiration, so responses stay byte-stable). Each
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

A state advance publishes to a watching account only when that account's
own transition carries Gmail history (a message added or deleted, or a
label change), so a calendar-, contact- or identity-only step moves
`historyId` but sends nothing. Each notification from a state advance has
a corresponding `history.list` record. The envelope is `message.data` =
standard-base64 of `{ "emailAddress", "historyId" }`; it lands in an
in-memory sink and, if a push endpoint is registered, is POSTed there.
Harness routes: `GET` / `DELETE /test/gmail/pubsub/messages`,
`POST /test/gmail/pubsub/publish` (explicit `{emailAddress, historyId}`,
not gated), `POST /test/gmail/pubsub/push-endpoint`. Other push surfaces
are in `src/push.rs`.

### Mutations

```
POST   /gmail/v1/users/me/messages/{id}/modify
POST   /gmail/v1/users/me/threads/{id}/modify
DELETE /gmail/v1/users/me/threads/{id}
POST   /gmail/v1/users/me/messages/batchModify
POST   /gmail/v1/users/me/messages/batchDelete
```

The client splits on target: a message target uses `messages/{id}/modify`,
a thread target `threads/{id}/modify`, and a thread delete issues
`DELETE /threads/{id}` only when the thread already sits in TRASH (every
other destroy is a move-to-trash through `modify`). The bulk path posts
`messages/batchModify` for flag changes and moves and
`messages/batchDelete` for permanent deletion, up to 1000 ids per request.
`batchModify` sends `ids`, `addLabelIds` and `removeLabelIds` (either
label array may be empty). For a larger patch the client splits each label
array into chunks of up to 100, each applied to the current batch of ids;
after 404 bisection later chunks continue with the surviving ids.

Bodies are `{ addLabelIds: [...], removeLabelIds: [...] }` (plus `ids` for
the batch forms). `messages/{id}/modify` answers 200 with the updated
Message, `threads/{id}/modify` 200 with `{ id, historyId, messages: [...]
}`, and `batchModify` / `batchDelete` / `DELETE /threads/{id}` 204 with a
zero-byte body (Gmail documents an empty success body for both
[batchModify](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/batchModify)
and
[batchDelete](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/batchDelete);
the client judges success by status). A thread the account cannot see is
`notFound`.

To stage the client's permanent-delete fallback, return
`{ status = "403", message = "Permanent deletion is forbidden" }` from
`on("gmail", "batch_delete", fn)`: the mock answers 403 with
`errors[0].reason = "forbidden"` before deleting anything. Set `reason =
"insufficientPermissions"` for the other fallback reason, or `reason =
"domainPolicy"` for a policy refusal the client surfaces as a failure.
After a scope refusal the client sends `batchModify` with `addLabelIds:
["TRASH"]` and `removeLabelIds: ["INBOX", "SPAM"]`; declare a trash-role
mailbox so the mock can apply it.

#### Combined add-and-remove

Gmail has no move verb. A bulk move is one `batchModify` that adds the
destination label and removes the other exclusive container labels
(`INBOX`, `SPAM`, `TRASH`), plus a supplied source label if it still needs
removal. An archive move has an empty `addLabelIds` because All Mail has
no label. Message, thread and batch modify all apply both halves together.

Adds apply first, then removes. That makes `add INBOX` + `remove [SPAM,
TRASH]` (un-spam / un-trash, where the removed containers outrank the
added one) resolve to plain inbox membership and keeps a move from passing
through a container-less state. A label named in both lists nets out to
removed (unspecified in real Gmail; the mock pins a deterministic
answer). `SPAM` and `TRASH` removals resolve through the account's `junk`
and `trash` role mailboxes.

#### Archive and the two refusals

Removing a message's last container label with nothing added archives it:
the message stays in All Mail with no container label. The fixture spells
that as membership in a `role = "archive"` mailbox, which projects to no
Gmail label, so an archived message reads back exactly as real Gmail
serves it. A patch that would empty the mailbox set therefore lands the
message in the archive mailbox. That fallback is Gmail-only: the same
shape on JMAP (`Email/set` emptying `mailboxIds`) is refused with
`invalidProperties`; see `docs/protocols/jmap.md`
§ "`mailboxIds` can never end up empty".

Two cases the fixture cannot represent are refused with `400
invalidArgument` naming the missing declaration, before anything is
applied (no partial application, no state advance, no history record):

- the patch would empty the mailbox set and the account declares no
  `role = "archive"` mailbox;
- `addLabelIds` names a role-backed system label (`INBOX` / `TRASH` /
  `SPAM` / `IMPORTANT`) the account declares no role mailbox for.
  `IMPORTANT` is a flag in real Gmail, but the mock models it as
  membership in a `role = "important"` mailbox.

Every form judges the whole request first (target set resolved, each
target's final memberships planned) and commits only if all targets are
representable, atomically against concurrent steps. A thread or batch
whose last message would need the missing archive mailbox leaves the
earlier messages untouched too. A message whose final sets equal its
current ones is not written, so a repeated patch records no transition.
Duplicate modify ids apply once.

For `batchModify`, a message absent from the requesting account refuses
the entire patch with `404 notFound`; shared label operands are checked
first, then all message ids resolve before any patch is planned. A fixture
can thereby drive the client's 404 bisection with a batch mixing live and
absent ids, and a retry with only live ids succeeds. `batchDelete` skips
absent ids and returns 204 after deleting the live ones.

Limits: `batchModify` allows up to 1000 `ids`; message and thread `modify`
each allow up to 100 `addLabelIds` and independently up to 100
`removeLabelIds`. Duplicates count. After the Lua hook and before
resolving any target, an over-limit array is `400 invalidArgument` with the
field name and maximum in `error.message`, changing nothing. See Gmail's
[batchModify](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/batchModify),
[message modify](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/modify) and
[thread modify](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.threads/modify).

#### Label ids a client may write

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

The thread form is the message form looped over the thread's messages, one
commit per message, so `history.list` emits one record per message whose
labels actually moved and none for an unchanged one, as real Gmail does.
That keeps a whole-thread change distinguishable from a single-message one.

`fixtures/gmail-bulk-move.lua` stages every container the bulk paths can
name; `fixtures/gmail-threads.lua` declares a junk mailbox with a message
in it, so its un-spam path is observable too.

### SendAs / signatures

```
GET   /gmail/v1/users/me/settings/sendAs
GET   /gmail/v1/users/me/settings/sendAs/{email}
PATCH /gmail/v1/users/me/settings/sendAs/{email}
```

Rows project from the fixture's sending identities (`[[send_as]]`, see
`docs/fixture-format.md`), the same rows JMAP `Identity` serves, and
scope to the bearer's account. The list is never empty: every account
carries its own address as the primary (and, unless another row is
authored default, the default) identity. `{email}` is the row's
`sendAsEmail` spelled exactly as the list returns it, matched as an exact
string, so `sales@EXAMPLE.com` or `"sales"@example.com` does not find a
`sales@example.com` row; rows spelling one mailbox differently are
distinct resources.

PATCH is a sparse merge of `displayName` / `replyToAddress` / `signature`
/ `isDefault` / `treatAsAlias`; `isDefault: true` clears the flag on the
account's other rows, and `isPrimary` is ignored. A non-object body, a
string field holding anything but a string or `null`, or a flag holding a
non-bool is `400 invalidArgument` with nothing applied. Echoing the
current `replyToAddress` keeps a longer JMAP `replyTo` list intact; a
different value replaces it. A change to `displayName`, `replyToAddress` or
`signature` advances the account state (it is also a JMAP Identity
change), moving `historyId` with no `history.list` record; `isDefault` /
`treatAsAlias` alone record nothing.

### Sending and thread ids

`POST /messages/send` accepts base64url RFC 822 `raw` and an optional
`threadId`. With none, the sent message starts its own thread. An explicit
thread id is an opaque non-empty string; send and draft writes reject an
empty or non-string `threadId` with 400 `invalidArgument`.

### Drafts

The client creates drafts with `POST /drafts` and a `message` containing
base64url RFC 822 `raw` and an optional `threadId`. The response carries a
stable draft `id` and its current `message`. Handles are scoped to the
bearer account.

- `GET /drafts/{id}?format=full` includes the structured MIME payload;
  `format=raw` returns the original bytes as base64url.
- `PUT /drafts/{id}` replaces the message under the same handle; a
  replacement inherits the old thread when `threadId` is omitted.
  Replaying the current bytes and thread in the Drafts mailbox returns the
  existing message.
- `DELETE /drafts/{id}` retires the draft, 204.
- `POST /drafts/send` takes the draft `id` and optionally a replacement
  `message` (the client restamps the Date header at send time), retires
  the draft and returns a new message filed in Sent. A refused send leaves
  the draft readable under its original handle.

Create and update require a Drafts-role mailbox; send requires a
Sent-role mailbox (a missing one is 404 `notFound`). Send answers the new
Message itself, not a draft wrapper. Each replacement or send records the old message's
deletion and the new message's creation in one account transition.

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

### Lua hooks

Every Gmail handler consults `on("gmail", <command>, fn)` once per
request, before any semantic check or mutation, so an override means the
operation did nothing (an independently triggered announce may still have
advanced the fixture). A quoted 4xx or 5xx status string selects the HTTP
status; any other status string selects HTTP 400 and supplies its default
reason. The optional Gmail-only `reason` sets `errors[0].reason`
independently: omitted or `nil` keeps the status's default, a non-blank
UTF-8 string is emitted verbatim, and anything else (non-string, empty or
whitespace-only, invalid UTF-8) returns HTTP 500 `internalError` before the
operation runs, with a stderr diagnostic naming the hook. A callback
execution failure also returns 500 `internalError`; see
[Lua callback execution failures](../fixture-format.md#lua-callback-execution-failures).
Co-mounted Drive hosting is not hooked.

- Reads: `profile`, `list_labels`, `list_threads`, `get_thread`,
  `list_messages`, `get_message` (`req.message_id`), `history`,
  `get_attachment` (`req.message_id`, `req.attachment_id`), `get_draft`
  (`req.draft_id`), `list_filters`, `get_vacation`.
- `send_as`: one command for the SendAs list, get and PATCH, consulted
  before the PATCH body is decoded, with no request fields.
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

```json
{
  "id": "<opaque>",
  "threadId": "<opaque>",
  "labelIds": ["INBOX", "UNREAD", "Label_42"],
  "snippet": "first 100 chars of body",
  "historyId": "<u64>",
  "internalDate": "<unix-ms-as-string>",
  "sizeEstimate": <bytes>,
  "payload": <MimePart>,
  "raw": null
}
```

`internalDate` is Unix milliseconds as a quoted string, not ISO 8601.
`historyId` is quoted too. `labelIds` is always an array, never null.

### MIME payload tree

```json
{
  "partId": "0",
  "mimeType": "multipart/alternative",
  "filename": "",
  "headers": [{"name": "From", "value": "..."}, ...],
  "body": {"size": 0, "data": null, "attachmentId": null},
  "parts": [
    {
      "partId": "0.0",
      "mimeType": "text/plain",
      "headers": [...],
      "body": {"size": 13, "data": "<base64url of body>", "attachmentId": null}
    }
  ]
}
```

The client looks up these headers case-insensitively: `From`, `To`, `Cc`,
`Bcc`, `Reply-To`, `Subject`, `Message-ID`, `References`, `In-Reply-To`,
`List-Unsubscribe`, `List-Unsubscribe-Post`, `Disposition-Notification-To`,
`Authentication-Results`.

Body data is base64url without padding. The client skips `text/x-amp-html`
parts and reads `text/vnd.google.email-reaction+json` parts as emoji
reactions; the mock emits neither.

A part is an attachment when `body.attachmentId` is non-null AND the part
has a `filename` or a `Content-ID` header. The client deduplicates
attachments by `attachmentId` when one blob appears in multiple parts.

### What the mock emits

A structured message's payload walks the same MIME tree IMAP serves
(`src/mime.rs`; `docs/protocols/imap.md` "Message bodies"): a
root `text/plain` or `text/html` leaf, a root `multipart/alternative`
(plain then HTML) when both are stored, and a root `multipart/mixed`
holding that body first and one attachment leaf per attachment. The root
carries the message headers plus its own `Content-Type`; every node
carries its own MIME headers. Part ids: root `""`, its children `"0"`,
`"1"`, ..., a nested child `"0.1"`. Text leaves carry the decoded value as
base64url `body.data`; attachment leaves carry `body.attachmentId` (the
blob id) and no data; a multipart carries `body.size` 0. `snippet` is cut
from the plain text, or the HTML source when only HTML is stored. A
raw-bytes message is one root `text/plain` leaf over the whole raw block.

## Label semantics

`labelIds` on a message drives every keyword / folder relationship the
client cares about: `UNREAD` means not read (absence means read),
`STARRED` starred, `IMPORTANT` important, the container labels (`INBOX`,
`SENT`, `DRAFT`, `TRASH`, `SPAM`) the container the message lives in, and
anything else a user tag.

Projection from the fixture:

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
- Keywords: `$seen` absent adds `UNREAD`; `$flagged` adds `STARRED`;
  `$draft` adds `DRAFT`; any other non-empty, non-`$`-prefixed keyword is
  the user label `Label_<keyword>`.

### Categories

`labels.list` always includes `CATEGORY_PERSONAL`, `CATEGORY_SOCIAL`,
`CATEGORY_PROMOTIONS`, `CATEGORY_UPDATES` and `CATEGORY_FORUMS`, each with
its id as name and type `system`. A message carries at most one category,
via the fixture's optional `gmail_category`. Category membership counts
toward label counts and filters but is independent of mailbox membership
and keywords, so category-only writes produce no JMAP email change or IMAP
flag change.

### User labels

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

## Pagination

Thread and message lists use opaque `nextPageToken` cursors. `history.list`
is not paged (see "History").

## Drive attachment hosting

Ratatoskr's client hosts an over-limit Gmail attachment in Drive and sends
a link. Real Drive is a separate host; the client joins every Drive URL to
a configurable Drive base (default `https://www.googleapis.com`). The mock
serves Drive on the Gmail listener (paths do not collide with `/gmail/v1`)
rather than on a listener of its own, whose sentinel name the harness
would reject. A harness run reaches it only once the consumer points
`drive_base` at the Gmail endpoint.

- `POST /upload/drive/v3/files?uploadType=resumable` (bearer; any other
  `uploadType` is 400), headers `X-Upload-Content-Type` /
  `X-Upload-Content-Length`, JSON `{ name, mimeType }`. 200 with the
  session URI in `Location`:
  `{listener base}/upload/drive/v3/files/session/upload-N`. The client
  admits a session URI only on the Drive base origin and under its
  `upload/drive/v3/files` subtree. The base is the listener's bound
  address, never the request `Host`.
- `PUT {session}` with `Content-Range: bytes a-b/total` (no bearer: the URI
  is the credential): `308` with `Range: bytes=0-N` and no `Location` until
  the last byte, then 200 `{ kind, id: "gdrive-file-N", name, mimeType }`.
  The total must equal the declared `X-Upload-Content-Length`. The byte
  rule is the one OneDrive shares (see `docs/protocols/graph.md`
  "OneDrive"): gaps and differing overlaps are refused (400 here), a window
  is acknowledged at most to its own end, a replayed final window returns
  the same file.
- `DELETE {session}` cancels a live session with Google's `499`; an
  unknown or committed session is 404.
- `POST /drive/v3/files/{id}/permissions` (bearer) `{ role: reader |
  commenter | writer, type: anyone | domain (+domain) | user / group
  (+emailAddress) }` returns 200 `{ kind, id }` (the client needs a JSON
  body before it reads the link). Recorded on the file.
- `GET /drive/v3/files/{id}` (bearer, `fields` ignored) returns the file
  with `webViewLink` on the listener base. A file of another account is
  404.

Uploads are process-volatile, listed on `GET /test/cloud/files`, and
cleared by `POST /test/fixture/reset` (id counters never rewind).
