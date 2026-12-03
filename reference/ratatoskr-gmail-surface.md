# Ratatoskr's Gmail REST API client surface

What the v0 Gmail mock has to satisfy. Distilled from
`<ratatoskr>/crates/gmail/` on 2026-05-06. Source-of-truth lives
there; this file is a cheat sheet so we don't have to fan out every
turn.

Mail sync, plus Drive attachment hosting co-mounted on the same
listener (see the Drive section).

## Connection / transport

- Base URL: `https://www.googleapis.com/gmail/v1/users/me`. Mock
  serves `/gmail/v1/users/me/...` over plain HTTP.
- People API base: `https://people.googleapis.com/v1/`. Out of scope
  for v0 mail; will land alongside contacts.
- HTTP/1.1, JSON, UTF-8.
- Bearer auth: `Authorization: Bearer <token>` on every request
  (`client.rs`). Refresh on 401; the mock returns 401 only under
  `[oauth] enforce = true` (see `reference/ratatoskr-oauth-surface.md`).
- Concurrency: 10 worker tasks during initial thread fetch
  (`sync/mod.rs`), 5 during delta sync (`sync/delta.rs`). No
  per-account cap on the wire; v0 mock has no concurrency cap.
- Retry: 3 attempts on 429 with 1 s initial backoff
  (`client.rs`). v0 mock never emits 429.

## Mail-sync endpoints

### Profile

```
GET /gmail/v1/users/me/profile
```

Response (`api.rs`):

```json
{
  "emailAddress": "alice@example.com",
  "messagesTotal": <int>,
  "threadsTotal": <int>,
  "historyId": "<u64-as-string>"
}
```

The `historyId` is the cursor for the History API; the client stores
it after every cycle.

### Labels

```
GET /gmail/v1/users/me/labels
```

Response (`api.rs`):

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
    {
      "id": "Label_42",
      "name": "Newsletters",
      "type": "user",
      ...
    }
  ]
}
```

System label IDs ratatoskr recognises (`sync/labels.rs`):

`INBOX`, `SENT`, `DRAFT`, `TRASH`, `SPAM`, `IMPORTANT`, `STARRED`,
`UNREAD`. Anything else with `type: "user"` becomes a user-defined
tag.

### Thread list

```
GET /gmail/v1/users/me/threads
    ?includeSpamTrash=true
    &q=<gmail query>
    &maxResults=100
    &pageToken=<token>
```

Query:

- `includeSpamTrash`: bifrost sends `true` on every list. Must be
  `true` or `false` (else 400 `invalidArgument`); the mock lists Spam
  and Trash whatever its value.
- `q`: Gmail search query. bifrost's inventory and history send none;
  its search (thread-shaped on this route, message-shaped on the
  message list) sends the query its encoder builds plus any raw
  provider query. See "Search (`q`)" below.
- `maxResults`: page size, default 100.
- `pageToken`: opaque continuation cursor.

Response:

```json
{
  "threads": [
    {"id": "<thread-id>", "snippet": "...", "historyId": "<u64>"},
    ...
  ],
  "nextPageToken": "<opaque>",
  "resultSizeEstimate": 42
}
```

`nextPageToken` absent on the last page.

### Thread fetch (full detail)

```
GET /gmail/v1/users/me/threads/{threadId}?format=full
```

Returns a `GmailThread` with nested `messages[]`. Each message has
the wire shape described under "Message model" below
(`api.rs`, `storage.rs`).

### Message list (bifrost's message-centric backfill)

```
GET /gmail/v1/users/me/messages
    ?includeSpamTrash=true
    &q=<gmail query>
    &maxResults=100
    &pageToken=<token>
```

bifrost's `GoogleAccount` is message-centric, not thread-centric: it
backfills via `messages.list` (page 1 is the first backfill call) and
hydrates each result through `messages.get`. The legacy `threads`
surface does not satisfy it.

Response:

```json
{
  "messages": [
    {"id": "<message-id>", "threadId": "<thread-id>"},
    ...
  ],
  "nextPageToken": "<opaque>",
  "resultSizeEstimate": 42
}
```

Same parameters and `t.<offset>` paging contract as the thread list.
Most-recent message first, id-lex tiebreak.

### Search (`q`)

Both list routes evaluate `q` through `src/gmail/search.rs`, whose
module docs are the full rule set. The query is parsed and validated
whole before any message is read; an unmodelled piece is a hard 400
(`reason: invalidQuery`) whose message names it, never a silent
full-list dump. `resultSizeEstimate` and paging count matches only.

- Grammar: juxtaposition is AND; upper-case `OR` binds tighter than
  juxtaposition, as in Gmail (`a b OR c` is `a AND (b OR c)`);
  parentheses; a leading `-` negates a term or group; quoted values
  with `\"` / `\\` escapes. Refused: `AND`, `{...}`, `+word`,
  `field:(...)` groups, every other operator.
- Operators: `from:` / `to:` (`to:` covers To, Cc and Bcc; a bare
  mailbox address compares equal, anything else is a word phrase),
  `subject:`, `filename:`, a bare term (senders, recipients, subject,
  body text and HTML text, attachment names), `has:attachment`,
  `in:inbox|sent|drafts|trash|spam|anywhere`, `label:` (an exact label
  id first, then a display name with spaces and `/` as `-`),
  `after:` (inclusive) / `before:` (exclusive) as Unix seconds or
  `YYYY/M/D` at UTC midnight against `internalDate`, and
  `larger:` / `smaller:` (`K` / `M`, 1024-based) against
  `sizeEstimate`.
- Text matches whole words, case-insensitively, within one field
  value, quoted or not: no prefix matching.
- A thread is listed when one of its messages matches the whole query.

`label:<id>` is a compatibility extension: Gmail documents display
names for `label:`, while bifrost sends container ids there.

bifrost encoder shapes this grammar reads differently from their
structured intent: an `Or` whose operand is a multi-term `And` (or a
two-sided date range, or the archive expansion) is emitted ungrouped,
so `(a b OR c)` means `a AND (b OR c)`; and a `Body` value is emitted
bare, so a body search for `in:trash` is a folder filter. The mock
evaluates the query as Gmail would, which is what exposes both.

### Message fetch (per-message hydration)

```
GET /gmail/v1/users/me/messages/{messageId}?format=metadata|full|minimal|raw
```

`metadata` / `full` / `minimal` share the structured `message_value`
projection (the "Message model" shape below); bifrost parses each
leniently. `raw` is the exception: it drops the structured `payload`
and emits a top-level base64url `raw` field carrying the assembled
RFC 822 bytes (the same `assembled_rfc822` the IMAP `BODY[]` and
Graph `$value` paths use). bifrost's `raw_bytes()` reads that field
and errors `ParseFailed` without it. Default format is `full`.
Unknown id -> 404 (`reason: notFound`).

### Message attachment fetch

```
GET /gmail/v1/users/me/messages/{messageId}/attachments/{attachmentId}
```

Returns `{ "data": "<base64url>", "size": <int> }` (`api.rs`).
v0 fixtures carry no attachments, so any call gets a 404 with the
canonical Gmail error envelope.

### History (incremental sync)

```
GET /gmail/v1/users/me/history
    ?startHistoryId=<u64>
    &maxResults=500
    &historyTypes=messageAdded
    &historyTypes=messageDeleted
    &historyTypes=labelAdded
    &historyTypes=labelRemoved
    &pageToken=<opaque>
```

Response (`types.rs`):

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

The client persists `historyId` between cycles. A 404 on this
endpoint (or an error mentioning `historyId`) triggers a full
re-sync (`sync/delta.rs`).

`historyId` is the per-account change-log counter mapped to the
reported space as `counter + 1`, so a freshly-loaded fixture reports
`1` and each applied change-script step advances it by one. The mock
walks the requesting account's change log and projects one history
record per transition newer than `startHistoryId`:

- A newly observed lifetime -> `messagesAdded` (full `message` body, so
  bifrost's `changes_from_history` reads `labelIds` and emits a
  `ScopeChange::Added` per label).
- A retired lifetime -> `messagesDeleted` with the message id and
  the thread id observed for that lifetime.
- A label-set delta on an updated email -> `labelsAdded` /
  `labelsRemoved` with the precise `labelIds` that moved (bifrost
  applies each as a `ScopeChange::Added` / `Removed`). Each wrapper
  carries the thread id observed when the label set changed.

Each add or delete from a change step is logged under the account
that owned that lifetime, even when the step reuses the id in another
account. An add carries the body and labels observed at the transition
boundary. If the lifetime also ended inside the step, the snapshot
comes from its retirement. Polling history later returns that snapshot
with the add record's historyId.

The label delta (the change log's `email_label_changes`) is derived
by `record_transition`, not supplied by the writer: it compares each
surviving email's label set at the previous transition
(`Observed::emails`) with its label set now. A replacement with the same
id starts a new lifetime even if it preserves the account and thread.
Every writer reports label movement - the
change-script step applier (a change that arrives from the server),
the served Gmail verbs (`modify_one`, a change the consumer made
itself), and JMAP / IMAP / Graph writes alike (a Graph send reports
`DRAFT` removed and `SENT` added). A multi-op change step reports its
net change, one record per transition. A mailbox role change relabels
its members (`INBOX`, `TRASH`, ...) without touching them, so they
are re-observed too and report label records only. A created or
destroyed message gets no label record; `messagesAdded` /
`messagesDeleted` cover it. Either way the record is MESSAGE-scoped, never
thread-scoped - which is what lets a consumer tell "one message of
this thread changed" apart from "every message in this thread
changed". A `startHistoryId` older than the bounded ring can
reconstruct returns a 404 mentioning `historyId`, driving the
full-resync fallback. A `startHistoryId` PAST the current id was never
issued and is a 404 too (answering it with an empty delta would hand
back a lower watermark the client then checkpoints). `startHistoryId`
equal to the current id returns an empty `history[]` paired with the
current id. A `startHistoryId` that is present but not a number is
`400 invalidArgument`; omitted (or `0`) means from the seed.

The account change log is shared with every other resource the account
owns, so non-mail transitions (a Graph category write, a sending
identity change, a calendar or contact write) advance `historyId` too.
They produce NO record: a record is emitted only if it carries at least
one change of a requested type, which is real Gmail's rule (history
covers mailbox changes only, and `historyId` is monotonic but not
dense). The top-level `historyId` stays the account head regardless, so
a page whose records were all filtered still moves the client's
checkpoint forward; bifrost checkpoints an empty final page by design.
`historyTypes` repeats; each named type keeps its half of a record
(`messageAdded`, `messageDeleted`, `labelAdded`, `labelRemoved`),
omitting the parameter keeps all four, and an unrecognised value is
`400 invalidArgument` rather than dropped (dropping it would turn a
misspelt filter into an unfiltered success). Record ids are the
transition's own id whatever was filtered around it.

Non-mail transitions share the bounded 256-entry ring, but evicting
them does not evict a Gmail cursor. The account log remembers the
newest evicted transition that carried Gmail history (a message added
or deleted, or a label change); a `startHistoryId` at or after it is
still answered, because every transition lost between it and the ring
front would have produced no record. Only a cursor from before an
evicted mail change gets the 404 / full-resync answer.

Pub/Sub publication follows the same rule. A state advance publishes
to a watching account only when that account's own transition carries
Gmail history, so a calendar-, contact- or identity-only step moves
`historyId` but sends no notification, and every notification's
follow-up `history.list` finds a record. The watch's `labelIds` filter
is stored but not applied. `POST /test/gmail/pubsub/publish` is an
explicit publish and is not gated.

A message body carries the history counter of its last email or
Gmail label change, with `1` for an untouched fixture message.
Bifrost uses this value as the message's `ServerVersion`. A mailbox
role change can advance the version of a message whose Gmail labels
changed. The version survives change-log eviction. Messages embedded
in `messagesAdded` carry the record's history id. The profile and thread
envelopes report the account head.

An opted-in stale-inventory window can surface a retired message id
in `messages.list` and its contribution to `threads.list`. Single
message and thread reads resolve live mail. A held inventory request
can depend on this history handler building the response with the
announced record after `historyTypes` filtering. See
[fixture change triggers](fixture-format.md#request-ordered-change-triggers-optional).

### Mutations

```
POST   /gmail/v1/users/me/messages/{id}/modify
POST   /gmail/v1/users/me/threads/{id}/modify
DELETE /gmail/v1/users/me/threads/{id}
POST   /gmail/v1/users/me/messages/batchModify
POST   /gmail/v1/users/me/messages/batchDelete
```

bifrost's mutation pipeline (`google pim.rs::modify_target`) splits
on the target: a `MutationTarget::Message` becomes the singular
`messages/{id}/modify`, a `MutationTarget::Thread` becomes
`threads/{id}/modify`, and `delete_thread` issues
`DELETE /threads/{id}` only when the thread already sits in TRASH
(every other destroy is a move-to-trash through `modify`).

The two `batch*` forms are driven too, by a different pipeline:
bifrost's BULK driver (`google account/mutation.rs`) posts
`messages/batchModify` for `bulk_set_flags` / `bulk_move` and
`messages/batchDelete` for `bulk_destroy`, batching ids up to
`GMAIL_BATCH_MODIFY_LIMIT`. (An earlier revision of this doc said
bifrost did not drive them; that has not been true since the bulk
driver landed.)

#### Combined add-and-remove

Gmail has no move verb, so a bulk move is ONE `batchModify` carrying
both the destination in `addLabelIds` and the container being left in
`removeLabelIds`. The mock honours both halves of a single patch on
every mutating path (`messages/{id}/modify`, `threads/{id}/modify`,
`messages/batchModify`), which matters as the bulk surface grows a
SOURCE: the request shape stays one round trip rather than a move plus
a per-message detach.

Ordering is adds first, then removes. That is what makes
`add INBOX` + `remove [SPAM, TRASH]` - Gmail's un-spam / un-trash,
where the removed containers outrank the added one - resolve to plain
inbox membership, and it keeps a move from passing through a
transiently container-less state. A label named in BOTH lists nets out
to removed; real Gmail's behaviour there is unspecified and no client
drives it, so the mock simply pins a deterministic answer.

`SPAM` and `TRASH` removals resolve through the account's `junk` /
`trash` role mailboxes, so a fixture that stages those containers gets
the real exclusive-container semantics rather than a no-op.

#### Archive, and the two fixture-authoring gaps the mock refuses

`removeLabelIds: ["INBOX"]` with nothing added is an ARCHIVE. Real
Gmail answers 200 and the message keeps existing with no container
label at all - it lives in All Mail, which is not a label. The fixture
format spells that state as membership in a `role = "archive"`
mailbox, which `Fixture::gmail_label_ids` deliberately projects to no
Gmail label, so an archived message round-trips to exactly the shape
real Gmail serves.

The fixture LOADER rejects an email with empty `mailbox_ids`, and that
rule stays: a mailbox-less email is not representable on the other
protocols the same fixture feeds (JMAP requires a non-empty
`mailboxIds`, IMAP and Graph both need a container, and the loader
derives an email's account from its mailboxes). The MUTATION is the
side that adapts - a patch that would empty the set lands the message
in the archive mailbox instead.

That fallback is Gmail-only. The same shape on JMAP (`Email/set`
emptying `mailboxIds`) is REFUSED with `invalidProperties`, because
RFC 8621 has no All Mail for the message to fall into; see
`reference/ratatoskr-jmap-surface.md` § "`mailboxIds` can never end up
empty". The divergence is the protocols disagreeing, not an
inconsistency in the mock.

Two cases the mock cannot represent are refused with a Gmail-shaped
`400 invalidArgument` naming the missing fixture declaration, after
rolling the patch back whole (no partial application, no state
advance, no history record):

- the patch would empty the mailbox set and the account declares no
  `role = "archive"` mailbox;
- `addLabelIds` names a role-backed system label (`INBOX` / `TRASH` /
  `SPAM` / `IMPORTANT`) the account declares no role mailbox for.

Both are loud on purpose. Swallowing the second silently turns a
consumer's move-to-trash into an archive: a 2xx, a passing gate, and
the wrong state on the server. `IMPORTANT` is a flag rather than a
container in real Gmail, but the mock models it as membership in a
`role = "important"` mailbox and bifrost emits it directly, so without
that mailbox it would be the same silent no-op.

For the thread and batch forms the archive refusal is found per
message, so earlier messages of the same request may already have been
applied when it fires; the label-id and container checks below run
once for the whole request first.

#### Label ids a client may write

Before any message is touched, every id in BOTH `addLabelIds` and
`removeLabelIds` must be writable, else the whole request is
`400 invalidArgument` ("Invalid label: ..."), as real Gmail answers an
invalid label id:

- the system labels `INBOX`, `TRASH`, `SPAM`, `UNREAD`, `STARRED`,
  `IMPORTANT`;
- any `Label_<x>` whose `<x>` is non-empty and does not start with `$`.

`SENT` and `DRAFT` are refused: real Gmail treats them as read-only
projections of a message's structure, and bifrost's flag translator
never sends them. `CATEGORY_*` is refused because the mock neither
models nor lists category labels, so no client reading `labels.list`
can have learned one here. Any other spelling (`Labl_work`) is refused.
A `Label_<x>` is accepted whether or not anything carries `<x>` yet: a
user label with no roleless mailbox behind it IS a user keyword in this
fixture model, listed by `labels.list` only while some message carries
it, so refusing an unlisted one would refuse a label the client saw
before its last carrier went away. A misspelt user-label SUFFIX
(`Label_wrok`) therefore still lands, as a new keyword label. A `$`
suffix is refused because those are the internal flag keywords that
already project as `UNREAD` / `DRAFT`. The arrays themselves must be
arrays of strings (absent or `null` is empty); a non-string entry is a
400 rather than being dropped while the rest of the patch applies.

`fixtures/gmail-bulk-move.lua` stages every container the bulk paths
can name, which is what a source-carrying bulk-move gate should point
at. `fixtures/gmail-threads.lua` declares a junk mailbox and stages a
message in it, so its un-spam path is observable too.

The thread form is deliberately the message form looped over the
thread's messages, one `modify_one` per message, so `history.list`
emits one record per message whose labels actually moved, exactly as
real Gmail does (a message the patch left unchanged gets none). A
thread-level history record would make a whole-thread change
indistinguishable from a single-message one and would defeat the
consumer gate that asserts a message's thread-mates kept their
membership.

Bodies are `{ addLabelIds: [...], removeLabelIds: [...] }` (plus
`ids` for the batch forms). `messages/{id}/modify` answers 200 with
the updated Message; `threads/{id}/modify` answers 200 with
`{ id, historyId, messages: [...] }` (bifrost's `GmailThread`); the
`batch*` forms and `DELETE /threads/{id}` answer 204. A thread the
account cannot see is a `notFound`, not a silent success.

### SendAs / signatures

```
GET   /gmail/v1/users/me/settings/sendAs
GET   /gmail/v1/users/me/settings/sendAs/{email}
PATCH /gmail/v1/users/me/settings/sendAs/{email}
```

Used for signature sync. Rows project from the fixture's sending
identities (`[[send_as]]`, see `reference/fixture-format.md`), the
same rows JMAP `Identity` serves. The list is never empty: every
account carries its own address as the primary (and, unless another
row is authored default, the default) identity, as real Gmail does.
PATCH is a sparse merge of `displayName` / `replyToAddress` /
`signature` / `isDefault` / `treatAsAlias`; `isDefault: true` clears
the flag on the account's other rows, and `isPrimary` is ignored. A
non-object body, or a string field holding anything but a string or
`null`, or a flag holding a non-bool, is `400 invalidArgument` with
nothing applied. Echoing the current `replyToAddress` keeps a longer
JMAP `replyTo` list intact; a different value replaces it.
A change to `displayName`, `replyToAddress` or `signature` advances
the account state (it is also a JMAP Identity change), which moves
`historyId` but, as for any non-message transition, emits no
`history.list` record; `isDefault` / `treatAsAlias` alone record
nothing.

### Drafts

Bifrost creates drafts with `POST /drafts` and a `message` containing
base64url RFC 822 `raw` and an optional `threadId`. The response includes
a stable draft `id` and its current `message`. Draft handles are scoped
to the bearer account and are issued when the API creates a draft.

- `GET /drafts/{id}?format=full` includes the structured MIME payload.
  `format=raw` returns the original bytes as base64url.
- `PUT /drafts/{id}` replaces the message under the same draft handle.
  A replacement inherits the old thread when `threadId` is omitted.
  Replaying the current bytes and thread in the Drafts mailbox returns
  the existing message.
- `DELETE /drafts/{id}` retires the draft and returns 204.
- `POST /drafts/send` takes the draft `id` and optionally a replacement
  `message`, which bifrost uses to restamp the Date header at send time.
  It retires the draft and returns a new message filed in Sent. A
  refused send leaves the draft readable under its original handle.

Create and update require a Drafts-role mailbox. Send requires a
Sent-role mailbox. Each replacement or send records the old message
deletion and new message creation in one account transition. Drafts
and sent copies use the shared fixture MIME and mailbox projections.

### Filters and vacation

`GET /settings/filters` returns the account's `filter` array.
`POST /settings/filters` stores `criteria` and `action` and returns them
with a deterministic id. Filter action label ids use the writable label
rules above. `DELETE /settings/filters/{id}` returns 204 or 404 for an
unknown id in that account.

`GET /settings/vacation` starts with `enableAutoReply: false`.
`PUT /settings/vacation` validates and replaces the settings object.
Both surfaces model settings persistence. Applying delivery filters and
sending automatic replies are outside this surface. Settings writes
leave mail history unchanged. Reset restores draft handles, filters,
and vacation settings to their initial state.

Lua write hooks are `create_draft`, `update_draft`, `delete_draft`,
`send_draft`, `create_filter`, `delete_filter`, and `update_vacation`.
Draft operations with an id expose `req.draft_id` and filter deletion
exposes `req.filter_id`. Quoted 4xx or 5xx status strings select the HTTP
status. Symbolic status strings remain Gmail reasons on HTTP 400.

## Message model

`types.rs`:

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

`internalDate` is Unix milliseconds as a quoted string, not ISO 8601
(`parse.rs`).

### MIME payload tree

`types.rs`:

```json
{
  "partId": "0",
  "mimeType": "multipart/alternative",
  "filename": "",
  "headers": [
    {"name": "From", "value": "..."},
    {"name": "Subject", "value": "..."},
    ...
  ],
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

Headers ratatoskr looks up case-insensitively (`parse.rs`):

`From`, `To`, `Cc`, `Bcc`, `Reply-To`, `Subject`, `Message-ID`,
`References`, `In-Reply-To`, `List-Unsubscribe`,
`List-Unsubscribe-Post`, `Disposition-Notification-To`,
`Authentication-Results`.

Body data: base64url without padding (`=` chars stripped). Decoded
via `decode_base64url_nopad()` (`parse.rs`).

Special MIME types:

- `text/x-amp-html`: skipped by parser (`parse.rs`; JMAP analogue,
  same skip logic in Gmail parse).
- `text/vnd.google.email-reaction+json`: emoji reactions, payload is
  small JSON (`parse.rs`). v0 mock does not emit these.

### Attachment parts

A part is treated as an attachment when:

- `body.attachmentId` is non-null, AND
- the part has either a `filename` attribute or a `Content-ID`
  header.

The client deduplicates attachments by `attachmentId` when the same
blob appears in multiple parts (`parse.rs`).

### What the mock emits

A structured message's payload walks the same MIME tree IMAP serves
(`src/mime.rs`; `reference/ratatoskr-imap-surface.md` "Message
bodies"): a root `text/plain` or `text/html` leaf, a root
`multipart/alternative` (plain then HTML) when both representations are
stored, and a root `multipart/mixed` holding that body first and one
attachment leaf per attachment. The root carries the message headers
plus its own `Content-Type`; every node carries its own MIME headers.
Part ids: root `""`, its children `"0"`, `"1"`, ..., a nested child
`"0.1"`. Text leaves carry the decoded value as base64url `body.data`;
attachment leaves carry `body.attachmentId` (the blob id) and no data;
a multipart carries `body.size` 0. `snippet` is cut from the plain text,
or the HTML source when only HTML is stored. A raw-bytes message is one
root `text/plain` leaf over the whole raw block.

## Label semantics

`labelIds` on a message drives every keyword/folder relationship the
client cares about (`parse.rs`):

- `UNREAD` -> not read; absence means read.
- `STARRED` -> starred / flagged.
- `IMPORTANT` -> important flag (v1 concern; v0 doesn't emit).
- System container labels (`INBOX`, `SENT`, `DRAFT`, `TRASH`, `SPAM`)
  -> the message lives in that container.
- Anything else -> user tag.

Mapping from saehrimnir's fixture:

- Fixture mailbox role -> Gmail system label id, applied to every
  email in that mailbox:
  | role       | label   |
  |------------|---------|
  | inbox      | INBOX   |
  | sent       | SENT    |
  | drafts     | DRAFT   |
  | trash      | TRASH   |
  | junk       | SPAM    |
  | important  | IMPORTANT |
  | archive    | (no label - Gmail's "archive" means "no INBOX") |
- No-role fixture mailboxes -> user labels with id `Label_<mb-id>`.
- Fixture `keywords`:
  - `$seen` absent -> add `UNREAD` to labelIds.
  - `$flagged` -> add `STARRED`.
  - `$draft` -> add `DRAFT`.
  - non-`$`-prefixed keywords -> become user labels with id
    `Label_<keyword>`.

### Deleting a user label

`DELETE /gmail/v1/users/me/labels/Label_<mb-id>` (`labels.delete`)
does what real Gmail does: the label goes and every message keeps
existing.

- Each message carrying the label has it stripped through the same
  per-message modify the `modify` endpoints use, so `history.list`
  reports one `labelsRemoved` per message. A message left with no
  container lands in All Mail (the `role = "archive"` mailbox, as in
  the archive section above).
- If any message would be left with no container and the account
  declares no archive mailbox, the whole delete is refused up front
  with the modify paths' `400 invalidArgument`, before anything
  changes. A fixture-model limitation, not Gmail behaviour.
- A user keyword with the label's id projects the same `Label_<mb-id>`
  and is cleared too, or the message would keep advertising a label
  that no longer exists.
- Child labels (nested by `parent_id`) survive, re-parented to the
  deleted label's parent. The label's ACL grants and stored color go
  with it.
- Label ids minted by `labels.create` (`Label_mock-mailbox-<n>`) are
  never reissued after a delete.

## Pagination

The thread and message lists use `nextPageToken` cursors. The client
treats them as opaque strings (`api.rs`). v0 mock uses `t.<offset>`.
`history.list` is not paged: it ignores `maxResults` and `pageToken`
and returns the whole filtered walk in one response with no
`nextPageToken`, which bifrost reads as the final page.

## Wire-format strictness

- camelCase everywhere (`types.rs` uses
  `#[serde(rename_all = "camelCase")]`).
- `internalDate` and `historyId`: numeric values quoted as strings.
- `labelIds`: array of strings, never null.
- `body.data`: base64url, no padding.
- 401 triggers token refresh; the mock emits it only under
  `[oauth] enforce = true`.
- 404 with `historyId` mentioned triggers full re-sync; v0 never
  emits 404 on the history endpoint with a valid token (we just
  return empty).

## Constants worth knowing

- `INITIAL_THREAD_FETCH_WORKERS = 10` (`sync/mod.rs`).
- `DELTA_THREAD_FETCH_WORKERS = 5` (`sync/delta.rs`).
- `HISTORY_MAX_RESULTS = 500` (`api.rs`).
- Thread list page size default: 100 (`sync/mod.rs`).
- Contact full-sync runs on the 20th delta cycle
  (`sync/delta.rs`).

## Drive attachment hosting (`src/gmail/drive.rs`)

bifrost hosts an over-limit Gmail attachment in Drive and sends a link
(`crates/google/src/account/cloud.rs`, `drive/api.rs`). Real Drive is a
separate host; bifrost joins every Drive URL to a configurable
`drive_base` (`GoogleAccount::with_drive_api_base`, default
`https://www.googleapis.com`), so the mock serves Drive on the Gmail
listener - the paths do not collide with `/gmail/v1` - rather than on a
listener of its own, whose sentinel name the harness would reject. A
harness run reaches it only once the consumer points `drive_base` at the
Gmail endpoint.

- `POST /upload/drive/v3/files?uploadType=resumable` (bearer; any other
  `uploadType` is 400), headers `X-Upload-Content-Type` /
  `X-Upload-Content-Length`, JSON `{ name, mimeType }`. 200 with the
  session URI in `Location`:
  `{listener base}/upload/drive/v3/files/session/upload-N`. bifrost
  admits a session URI only on the `drive_base` origin and under its
  `upload/drive/v3/files` subtree; the mock uses a subpath rather than
  Google's `?upload_id=` query so the anonymous session verbs have a
  path of their own outside the bearer layer. The base is the listener's
  bound address (`cloud::MountBase`), never the request `Host`.
- `PUT {session}` with `Content-Range: bytes a-b/total` (no bearer: the
  URI is the credential): `308` with `Range: bytes=0-N` and no
  `Location` until the last byte, then 200
  `{ kind, id: "gdrive-file-N", name, mimeType }`. The total must equal
  the declared `X-Upload-Content-Length`. The byte rule is the one
  OneDrive shares (`src/cloud.rs`; see
  `reference/ratatoskr-graph-surface.md` "OneDrive"): gaps and
  differing overlaps refused (400 here), a window acknowledged at most
  to its own end, a replayed final window returns the same file.
- `DELETE {session}` cancels a live session with Google's `499`; an
  unknown or committed session is 404.
- `POST /drive/v3/files/{id}/permissions` (bearer)
  `{ role: reader | commenter | writer, type: anyone | domain (+domain)
  | user / group (+emailAddress) }` -> 200 `{ kind, id }` (bifrost
  needs a JSON body before it reads the link). Recorded on the file.
- `GET /drive/v3/files/{id}` (bearer, `fields` ignored) -> the file with
  `webViewLink` on the listener base. A file of another account is 404.

Uploads are process-volatile, on `GET /test/cloud/files`, and cleared
by `POST /test/fixture/reset` (counters never rewind).

## Module layout

`src/gmail/` holds `mail.rs` (the Gmail API) and `drive.rs`. Google
People and Google Calendar are separate listeners (`src/people/`,
`src/gcal/`), as their real APIs are separate hosts.
