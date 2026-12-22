# JMAP

Fetch `GET /.well-known/jmap` or `GET /jmap/session` on the JMAP HTTP
base in the [readiness file](../orchestration.md). Both return the
session JSON directly. Use its `apiUrl` for method calls.

- For mail sync, see [reading mail](#reading-mail), [queries](#queries),
  [state and changes](#state-and-changes) and [push](#websocket-push).
- For sending, see [uploads and import](#uploads-and-import),
  [editing mail and mailboxes](#mail-writes), [identities](#identities)
  and [submissions](#submissions).
- For other data, see [JMAP calendars](jmap-calendar.md),
  [JMAP contacts](jmap-contacts.md) and [account owners](#principals).
- For harnesses, see [failures and logging](#failures-and-logging),
  [server quirks](#server-quirks) and
  [advertised limits](#advertised-limits).

## First request

With `fixtures/jmap-small.toml`, send this JSON to `POST /jmap/api`
with `Content-Type: application/json`.

```json
{
  "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
  "methodCalls": [
    ["Mailbox/get", {"accountId":"account-1"}, "boxes"],
    ["Email/query", {"accountId":"account-1","filter":{"inMailbox":"mbx-inbox"}}, "inbox"],
    ["Email/get", {"accountId":"account-1","ids":["email-002"],"fetchTextBodyValues":true}, "read"]
  ]
}
```

Expect HTTP 200. In `methodResponses`, look for the same call ids in
order. The first result lists Inbox and Archive. The second has
`ids: ["email-002","email-001"]` in newest-first order. The third has
`list[0].bodyValues["email-002:text"].value` equal to `Reply body.`.
For other fixtures, query first and pass the returned ids in a follow-up
get. The mock has [limited result reference support](#creation-references).

Each response is `[methodName, result, callId]` or
`["error", {"type":"..."}, callId]`. Later calls still run after a
method error. A successful method may also report individual failures
such as `notFound` or `notCreated`. A batch runs in order without
rollback across methods. An implicit `Email/set` response follows its
submission under the same call id.

## Session and accounts

By default you can omit authentication. A valid [OAuth](oauth.md)
access token selects the caller for `username` and `primaryAccounts`.
Without a recognised bearer the caller defaults to the fixture primary.
With `[oauth] enforce = true`, both session URLs, the API, uploads and
downloads require a valid bearer. Basic authentication cannot satisfy
that check.

**Pass a string `accountId` on each method.** The session default helps
the client choose it. Omitting it gives `invalidArguments`. An unknown
account gives `accountNotFound`. The bearer does not restrict which
declared account a method or blob path can name.

The session lists all accounts with `name`, `isPersonal` from the
fixture and `isReadOnly: false` even on shared accounts.
The following capability names use the `urn:ietf:params:jmap:` prefix.

| Capability | Availability |
|---|---|
| `core` | Session limits and collations |
| `mail` | Every account |
| `submission` | Every account, with `maxDelayedSend: 31536000` seconds and empty `submissionExtensions` |
| `principals` | Session and caller's account. Every account advertises `principals:owner` |
| `websocket` | Session, with `supportsPush: true` |
| `calendars` | Accounts with a listed calendar |
| `contacts` | Accounts with a contact folder |

The last two appear at session level when any account has them.
`primaryAccounts` names the caller for core, mail and submission,
plus calendars and contacts when available on that account.
The optional `urn:stalwart:jmap` extension enables extra date filters
in [mail search](#mail-search).

The session `state` and API `sessionState` are the same `sess-<16 hex>`
token. A change means the client should fetch the session again, for
example after losing a capability. Switching bearers or changing only
message data leaves it unchanged. Use the account's data state for
incremental sync.

## Principals

To resolve the owner of a shared account, find its
`urn:ietf:params:jmap:principals:owner` capability in
`accounts[accountId].accountCapabilities`. Send `Principal/get` with
the block's `accountIdForPrincipal` as `accountId` and its
`principalId` in `ids`.

The caller's account hosts the principal view. The session's
`urn:ietf:params:jmap:principals` capability includes that account id
and `currentUserPrincipalId`. Each fixture account has one owner
with id `principal-<accountId>`, type `individual` and both `name`
and `email` set to the account name. Omit `ids` to list all owners.
The response includes the request account's `state`, even when
looking up another account's owner.

## Supported methods and limits

| Type | Methods |
|---|---|
| Mailbox, Email | get, query, changes, set. Email also supports import |
| Thread | get, changes |
| Identity | get, changes, set |
| EmailSubmission | get, query, set |
| Principal, ParticipantIdentity, AddressBook | get |
| Calendar | get, changes |
| [CalendarEvent](jmap-calendar.md), [ContactCard](jmap-contacts.md) | get, query, changes, set |

For a known account, `Mailbox/queryChanges` and `Email/queryChanges`
give `cannotCalculateChanges`. Other unlisted methods normally return
`unknownMethod`, including other `/queryChanges`, `Core/echo`, `Email/copy`,
`Email/parse`, `SearchSnippet/get`, `Blob/*`, `VacationResponse/*`,
`Quota/get`, `SieveScript/*` and `ShareNotification/*`.

### Advertised limits

| Core limit | Value | When exceeded |
|---|---:|---|
| `maxCallsInRequest` | 16 | HTTP 400 before any calls run or log |
| `maxSizeRequest` | 10,000,000 bytes | HTTP 400 for oversized API JSON |
| `maxSizeUpload` | 50,000,000 bytes | HTTP 413 |
| `maxConcurrentRequests` | 4 | HTTP 429 |
| `maxConcurrentUpload` | 4 | HTTP 429 |
| `maxObjectsInGet` | 500 | Method error `requestTooLarge` |
| `maxObjectsInSet` | 500 | Method error `requestTooLarge` before any writes |

HTTP 400 and 429 limit responses use `application/problem+json` with
`type: "urn:ietf:params:jmap:error:limit"`, `limit`, `status` and
`detail`. API and upload concurrency limits are separate, each shared
across accounts and including time spent reading the body.

An explicit get counts requested ids. An all-records get checks the
full list and never truncates it. A set counts create, update and
destroy entries together. Implicit responses and actions on submission
success do not count towards call or object limits. `Email/import`
has no set object cap. Explicit id counts, set counts and `maxChanges`
validation precede Lua overrides. A Lua error override takes precedence
over the all-records result size check.

## Failures and logging

- To fail the next session fetch, send `POST /test/jmap/fail-open`
  with JSON `{"count":1}`. Either session URL consumes a failure before
  bearer checks. The default status is 503. See the
  [control plane](../orchestration.md) for sticky failures and reset.
- A malformed API JSON body gives HTTP 400, a wrong envelope shape
  (such as missing `using` or `methodCalls`) gives 422, and a non-JSON
  media type gives 415. Use arrays of capability strings and
  `[name, arguments, callId]` triples with string names and call ids.
- The [request log](../request-log.md) has one `jmap` row per explicit
  method in an admitted batch, including method errors. Look for
  `detail.call_id`, and when supplied, `account_id` and nonempty string
  lists from `ids` and `properties`. Uploads log `Blob/upload` with
  `account_id`. Session fetches and downloads produce no method rows.

In a [Lua fixture](../lua.md), register the exact method name with
`on("jmap", "Email/query", fn)`. The hook sees `req.call_index` and,
when supplied, `req.account_id` and `req.ids` (a 1-based list of
strings). Return nil to continue normally. Returning
`{ status = "serverFail", message = "Try again" }` replaces the method
with an error using those values as `type` and `description`. A
callback failure gives `serverFail` too.

## Server quirks

The method descriptions give the defaults. To simulate a server that
accepts a write but loses part of it, or returns unexpected keyword
spelling, enable individual [fixture switches](../fixture-format.md#server-quirks)
under `[quirks.jmap]` in TOML or `quirks({ jmap = { ... } })` in Lua.
All default to false.

For example, use a fixture email with `keywords = ["Work"]` and enable
both switches below. Patch it with `{"keywords/work":true}`, then read
it back with `Email/get`. Expect both `Work` and `work`. Removing `work`
still leaves `Work`. With both switches off, the first read shows only
`work` and the removal clears it.

```toml
[quirks.jmap]
stored_keyword_spelling = true
case_sensitive_keyword_patches = true
```

| Switch | Effect when true |
|---|---|
| `stored_keyword_spelling` | Return keywords as stored and keep distinct case variants in full maps on create, import and replacement. |
| `case_sensitive_keyword_patches` | Match decoded keyword member paths exactly. Differently cased paths can target separate entries in one patch. |
| `ignore_share_with` | Accept and discard `shareWith` on mailbox create or update, including member and right paths on update. Other valid edits apply. Even a sharing-only update appears in `Mailbox/changes`. `Mailbox/get` still omits sharing and IMAP ACLs stay unchanged. |
| `default_malformed_mailbox_fields` | On mailbox create only, use defaults for a non-string role, non-boolean subscription or non-integer order. Unknown role strings and integer range checks still apply. |
| `ignore_extra_mailbox_properties` | Drop unknown and server-set properties on mailbox create. `shareWith` has its own switch. |
| `out_of_range_sort_order` | Store any signed 64-bit integer on mailbox create or update. The [fixture switch](../fixture-format.md#server-quirks) controls initial and scripted orders separately. |
| `ignore_extra_import_properties` | Drop unsupported properties of each `Email/import` item. For example, a supplied `subject` disappears and the uploaded message supplies the subject. |
| `ignore_non_map_keywords` | Treat a non-object `keywords`, including null, as absent on email create or import. Map members and updates still require valid values. |
| `ignore_malformed_set_buckets` | Treat a non-object `create` or `update` as absent on `Email/set`, `Mailbox/set`, `CalendarEvent/set` and `ContactCard/set`. Valid sibling operations, including destroys, run. `Identity/set` and `EmailSubmission/set` stay strict. |
| `empty_invalid_import` | Treat a missing, null or non-object `emails` as an empty `Email/import`. Both result maps are null and the state stays unchanged. |

Keyword handling also applies to [submission success actions](#submission-success-actions).
Queries and unread counts always compare keywords case-insensitively.
These switches leave IMAP deletion protection, mailbox id matching,
patch pointer validation, `ifInState`, destroy validation and fixture
steps unchanged.

## Reading mail

`Email/get` and `Mailbox/get` return `accountId`, `state`, `list` and
`notFound`. Omit `ids` or send null to list all within the
[limits](#advertised-limits). Use `ids: []` for state alone. A string
array selects records in request order, including repeated ids.
Missing and foreign ids appear in `notFound`. IMAP `\Deleted` hides
messages from JMAP, including counts and downloads.

### Email/get

Every email includes these properties.

```
id, blobId, threadId, mailboxIds, keywords, size, receivedAt,
messageId, inReplyTo, references, sender, from, to, cc, bcc,
replyTo, subject, sentAt, hasAttachment, preview, textBody,
htmlBody, attachments
```

A narrower `properties` list still returns all these fields.
`mailboxIds` and `keywords` map names to true. `receivedAt` and
`sentAt` are UTC strings at second precision. `subject` and `preview`
can be null. Address lists contain `{name, email}` objects and message
id lists contain bare ids without angle brackets. Empty lists for these
address and message id fields normally read as null. `sender` comes
from the Sender header.

By default, `keywords` contains one ASCII lowercase key per keyword
([RFC 8621 section 4.1.1](https://www.rfc-editor.org/rfc/rfc8621.html#section-4.1.1)).
For example, `$Seen`, `Work` and `work` read as `{"$seen":true,"work":true}`.
Reading leaves fixture spellings and Graph categories intact. Mailbox
ids keep their case. See [server quirks](#server-quirks) to exercise
a client against mixed-case responses.

### Headers

Add `headers` to `properties` for ordered message headers with raw
values including leading whitespace and folds. Request individual
fields as `header:{name}[:as{Form}][:all]`, for example
`header:List-Unsubscribe:asURLs`.

Use `asRaw` (the default) on any header. The following headers limit
the parsed forms. Other headers allow any of the listed forms.

| Header | Parsed form |
|---|---|
| Subject, Comments, Keywords | `asText` |
| From, Sender, Reply-To, To, Cc, Bcc and their Resent variants except Resent-Reply-To | `asAddresses` or `asGroupedAddresses` |
| Message-ID, Resent-Message-ID, In-Reply-To, References | `asMessageIds` |
| Date, Resent-Date | `asDate` |
| List-Help, List-Unsubscribe, List-Subscribe, List-Post, List-Owner, List-Archive | `asURLs` |
| Return-Path, Received | Raw only |

- An invalid header property gives `invalidArguments` even for
  `ids: []`. Supply `properties` as a string array or null.
- The response key is the property exactly as requested. The header
  name matches case-insensitively. The last instance is served, or all
  of them in order with `:all`. An absent header is `null` (`[]` with
  `:all`).
- Values come from the actual message header block, also available
  from IMAP `BODY[HEADER]` and the whole-message download. With a
  fixture `body_raw_bytes` override, `from` and `to` also use those
  headers. Other fields such as `subject` may still reflect separate
  fixture values.
- `asRaw` keeps the leading whitespace and internal folds and drops the
  final CRLF. `asText` unfolds, decodes RFC 2047 words, trims and
  NFC-normalises.

### Bodies and attachments

Set `fetchTextBodyValues`, `fetchHTMLBodyValues` (also accepted as
`fetchHtmlBodyValues`) or `fetchAllBodyValues` to true. Without these
flags `bodyValues` is absent. Match each `textBody` or `htmlBody`
part's `partId` to a `bodyValues` entry containing `value`,
`isEncodingProblem` and `isTruncated: false`. The mock ignores
`maxBodyValueBytes`. Asking for all values includes both body lists,
without attachment data.

- Structured messages list each stored representation separately.
  Plain text uses `<id>:text`, HTML uses `<id>:html`. If neither is
  stored, the message has an empty plain part.
- Parsed raw deliveries, including imports, can have multiple parts
  with ids like `<id>:raw-<index>`. Values are decoded text. The part
  blob and its size use transfer-decoded bytes before text conversion.
- The opaque `body_raw_bytes` fixture override exposes the whole block
  as one plain part. This fixture field is a UTF-8 string. Use the message blob for the original bytes.
- Include `bodyStructure` in `properties` for the MIME tree. The root
  carries message headers and nested parts carry MIME headers. Leaves
  share ids with the part lists. Multipart nodes have null part and
  blob ids. An opaque override gives null for the tree.
- `attachments` lists parts with `blobId`, `name`, `type`, `size`,
  `cid`, `partId`, `isInline` and `disposition`. Inline parts use
  `disposition: "inline"`.

### Mailbox/get

Every mailbox includes `id`, `name`, nullable `parentId` and `role`,
`sortOrder` (default 0), `isSubscribed`, `myRights` and four counts.
The `properties` argument does not narrow the response. Roles are
`inbox`, `archive`, `drafts`, `sent`, `trash`, `junk` and `important`.
All nine rights are true (`mayReadItems`, `mayAddItems`, `mayRemoveItems`,
`maySetSeen`, `maySetKeywords`, `mayCreateChild`, `mayRename`,
`mayDelete`, `maySubmit`).

The four counts are `totalEmails`, `unreadEmails`, `totalThreads` and
`unreadThreads`. Unread means neither `$seen` nor `$draft`. A thread
counts as unread in a mailbox if it has a visible member there and
an unread message anywhere in the thread. For Trash only unread
messages in Trash count. For other mailboxes, ignore unread messages
filed exclusively in Trash.

## Queries

To continue, set `anchor` to the last returned id and `anchorOffset`
to 1. The anchor takes precedence over `position` and must still appear
in the filtered, sorted results, otherwise the call fails with
`anchorNotFound`. An exhausted query returns empty `ids`. The result
contains `accountId`, `queryState`, `canCalculateChanges: false` and
`position`. Request `calculateTotal: true` for `total`. Each page reads
the current account data, so `queryState` can change during a walk.

The [common query rules in RFC 8620 section 5.5](https://www.rfc-editor.org/rfc/rfc8620.html#section-5.5)
apply across the mock's query methods. `calculateTotal` defaults to
false and requires a Boolean when sent. `position` and `anchorOffset`
default to zero and require RFC 8620 `Int` values (within +/-(2^53-1)).
Negative positions count from the end of the filtered, sorted list and
clamp to zero. `anchor` and `limit` accept null as omission. An explicit
limit is an RFC 8620 `UnsignedInt`. If the mock applies a default or
reduces a requested limit, the response includes the applied `limit`.
Email, contact and calendar queries default to 50 and cap explicit
limits at 256. Mailbox queries cap explicit limits at 256. Submission
queries serve the requested limit as-is. For an empty page past the
end, Email, ContactCard and CalendarEvent keep the requested position
within the JMAP integer range. Mailbox and EmailSubmission clamp it
to the result count.

All five queries accept a comparator array or null for `sort`.
A comparator requires a string `property`.
`isAscending` defaults to true and requires a Boolean when sent.
`collation` requires a string when sent. Malformed fields return
`invalidArguments`. Unsupported sort properties or text collations
return `unsupportedSort`. The session advertises `i;ascii-casemap`
(ASCII letters mapped to uppercase before byte comparison),
`i;octet` (byte comparison) and `i;unicode-casemap` (RFC 5051 simple
titlecase and NFKD, then byte comparison). Omitting a text collation
selects the mock's Unicode lowercase ordering. A collation name affects only
`String` keys. Dates, times, numbers, booleans and opaque ids keep
their type-specific order.

### Email/query

Omit `filter` for an account-wide inventory. Use `inMailbox` to select
a mailbox. `after` includes messages received at the bound. `before`
excludes them. Both compare `receivedAt` at full precision. Send a
UTCDate such as `2026-01-15T11:00:00Z` or a Unix-seconds integer.
Strings require uppercase `T` and `Z`, with no numeric offset. A
fraction must be nonzero with no trailing zeros. Malformed dates give
`invalidArguments`.

The default order is newest `receivedAt` first. The final tiebreak
is always ascending id. Use these `sort` properties in comparator order.

| Property | Sort key |
|---|---|
| `receivedAt`, `sentAt`, `size` | Instant or byte count |
| `from`, `to` | First address's display name, falling back to its email |
| `subject` | Base subject with leading `Re:`, `Fw:`, `Fwd:` and trailing `(fwd)` stripped. Leading bracket tags stay |
| `hasKeyword` | Whether the message has the named keyword |
| `allInThreadHaveKeyword`, `someInThreadHaveKeyword` | All or any visible thread members in the account, including those outside the filter |

Each keyword comparator requires `keyword` or returns `invalidArguments`.

### Mail search

Search operates on JMAP-visible emails in the requested account. The
supported search conditions are `from`, `to`, `cc`, `bcc`, `subject`,
`body`, `text`, `hasAttachment`, and `hasKeyword`, alongside the
inventory conditions above. For recipient search, send an OR over `to`,
`cc`, and `bcc`. All keys in a condition must match. For nested
filters use an object containing just `operator` and `conditions`, for
example `{"operator":"OR","conditions":[{"to":"ada"},{"cc":"ada"}]}`.
`AND` requires all children to match, `OR` requires any and `NOT`
requires none. An empty condition object
matches every email. Missing or null `filter` is unfiltered. Malformed
objects and wrong value types return `invalidArguments`. Unimplemented
condition keys return `unsupportedFilter`, including inside a branch
that would be skipped during evaluation.

Text conditions match a Unicode-lowercased literal substring within a
single field, address, or body part. Address conditions search
display names, mailbox addresses, and their combined `Name <address>`
form. `text` searches those four address fields, the subject, and body
text. Body search includes plain text and HTML converted to text, using
decoded body parts for parsed messages. For opaque raw overrides, From
and To follow `Email/get` and body search uses the raw body slice decoded
as UTF-8 with replacement. Attachment filenames are outside full-text
search. `hasAttachment` matches the Email property, and `hasKeyword`
and the keyword sort comparators compare keyword names ASCII
case-insensitively.

With `collapseThreads: true`, after filtering and sorting, the
first matching Email id represents each thread. The resulting list
determines totals, positions and anchors. Anchoring on a collapsed-away
id returns `anchorNotFound`. A missing or null `collapseThreads`
defaults to false.

`attachmentName` and `inThread` return `unsupportedFilter`.

Set `[jmap] stalwart_jmap = true` in a fixture to advertise `urn:stalwart:jmap`
in the session's top-level capabilities. A query using `sentBefore` or
`sentAfter` must list that capability in the request's `using` array.
Without it those conditions return `unsupportedFilter`. Requesting the
capability on a session where it is disabled returns an HTTP 400
`unknownCapability` problem before any calls run. Both filters take
`UTCDate` bounds. The mock floors each bound and the message's `sentAt` to
the containing Unix second. Equality matches neither condition.
Standard `after` and `before` still compare `receivedAt`.

### Mailbox/query

Filter by `parentId` (null for roots), `name` (case-insensitive
substring), `role` (null for no role), `hasAnyRole` and `isSubscribed`.
All keys in a condition must match. Nested AND, OR and NOT operators
work as in mail search, including validation of every branch.

Sort by `sortOrder` (default value 0), `name` (text collations, with
a raw-byte tiebreak for the default) or `parentId` (opaque id).
The final tiebreak and default order are ascending id. By default
all matching ids are returned. An explicit `limit` caps at 256.

- `sortAsTree: true` visits parents before children, depth first,
  sorting siblings by the supplied comparators.
- `filterAsTree: true` drops a mailbox if any ancestor fails the filter.

## Thread/get

Omit `ids` or send null to list all threads in the request account.
A string array selects threads by id. Unknown ids go in `notFound`.
Each thread has an `id` and visible `emailIds` in ascending `receivedAt`
order, with ties broken by id. The response carries the account state.

Fixture messages keep their authored `thread_id`, defaulting to
the email id. For [server-created replies](../fixture-format.md),
the server looks up `inReplyTo` ids and then `references` in reverse
order in the same account. It joins the first matching parent with
an equivalent subject. Comparison ignores case, whitespace, leading
`[list]` tags and `Re:`, `Fwd:`, `Fw:`, `Aw:`, `Sv:` and `Vs:` prefixes.
Without a match the email starts its own thread.

`Thread/changes` tracks changes to visible thread membership. A
thread whose visible membership appeared in the window is `created`,
one that emptied (its last visible email destroyed or hidden) is
`destroyed`, and one that kept a visible member while that membership
changed is `updated`. A member's keyword change leaves the Thread -
which is only its `emailIds` - unreported.

## IMAP `\Deleted` is invisible to JMAP

The fixture keyword `$deleted` (case-insensitive) represents IMAP
`\Deleted`. As long as that flag is present, JMAP hides the email.

- `Email/get`, updates and destroys report `notFound`.
  `Email/query`, `Thread/get` and mailbox counts leave it out.
  Downloads that depended on this email alone give 404.
- Submitting the email gives `invalidProperties` on `emailId`.
- IMAP `STORE +FLAGS (\Deleted)` appears as a destroy in
  `Email/changes`. Removing the flag appears as a create. Only the
  two ends of the requested window matter.
- Creating, importing or patching an email to add `$deleted` gives
  `invalidProperties` on `keywords`, including in a submission success
  action. A fixture `email_update` step can stage this flag.
- A hidden member still blocks mailbox deletion.

## State and changes

Keep a cursor per account and type. A get with `ids: []` returns the
current state. Email, Thread, Mailbox, Calendar, CalendarEvent, ContactCard
and Identity share one account data token. Each change to that account
advances the token from the fixture seed to `<seed>.<n>`. Changes in
another account do not move it. Two accounts can show the same token.
[Submissions](#submissions) have a separate revision.

Try this sequence with `fixtures/jmap-incremental.toml`.

1. Read `Email/get` for `account-1` and save `state` (`inc-0`).
2. Send `POST /test/fixture/step` with JSON `{"expect":"new"}`.
3. Call `Email/changes` with `{"accountId":"account-1","sinceState":"inc-0"}`.
   Expect `created: ["email-003"]` and `newState: "inc-0.1"`.
   `Mailbox/changes` from the same starting token reports the Inbox
   count changes.
4. Fetch created and updated records and remove destroyed ids. Use
   `newState` as the next `sinceState` for that type. Repeat immediately
   while `hasMoreChanges` is true.

Each changes response includes `accountId`, `oldState`, `newState`,
`hasMoreChanges`, `created`, `updated` and `destroyed`. At the current
state the lists are empty and `hasMoreChanges` is false. An unrelated
change can advance the token with no ids for this type. A missing
`sinceState` gives `invalidArguments`. History covers 256 transitions
per account. Unknown or evicted states give `cannotCalculateChanges`.
Refresh the inventory when the cursor is lost. Fixture reset rewinds
the history.

For each touched id compare visibility at the two ends of the window.

| At start | At end | Result |
|---|---|---|
| Absent | Present | Created |
| Present | Present | Updated, including a destroy and re-create under the same id |
| Present | Absent | Destroyed |
| Absent | Absent | Omitted |

A mailbox also counts as updated if any of its four counts moved.
For example, a `$seen` change can affect other mailboxes in the same
thread. A `$flagged` change alone leaves counts alone.
`Mailbox/changes` includes `updatedProperties` with `totalEmails`,
`unreadEmails`, `totalThreads` and `unreadThreads` when every surviving
update on this page is count-only. Otherwise it is null, including
when there are no updates.

### Paging changes

Omit `maxChanges` or send null for one uncapped page. A supplied
limit must be a positive integer or the method gives `invalidArguments`.
The server returns the longest sequence of whole transitions whose
net total of created, updated and destroyed ids fits the limit.
A large first change can still fit after later changes cancel it out.

A page cannot report an id destroyed if it reappears at any later
known boundary in the window. If no boundary fits both rules, expect
`cannotCalculateChanges`. Retry with a larger cap or omit it. Each
call uses the history available then. An id reused after the first
page has already been served can still appear as a new creation later.

## WebSocket push

Connect to the advertised `ws://.../jmap/ws` with subprotocol `jmap`.
The handshake selects the bearer's account once, falling back to the
fixture primary even with enforcement on. Push starts immediately.
The server ignores client requests, including `WebSocketPushEnable`.
Use HTTP for method calls. The advertised `eventSourceUrl` returns 404.

A data change produces a text frame for the affected account. For
example, the first step of `fixtures/jmap-incremental.toml` produces this frame.

```json
{
  "@type": "StateChange",
  "changed": {
    "account-1": {
      "Email": "inc-0.1", "Mailbox": "inc-0.1",
      "Thread": "inc-0.1", "EmailDelivery": "inc-0.1"
    }
  }
}
```

These four names appear together even if only one type changed.
`CalendarEvent` and `ContactCard` appear for accounts with calendars
and contact folders respectively. Hiding events by removing the last
calendar also signals `CalendarEvent`. Frames contain no `sessionState`.
Use [changes](#state-and-changes) to find affected ids.

`GET /test/push/jmap` lists frames across accounts even without
connected sockets. `POST /test/fixture/reset` clears this history
and keeps live WebSocket registrations.

## Uploads and import

1. POST raw bytes to `/jmap/upload/{accountId}` with a Content-Type
   (default `application/octet-stream`). HTTP 201 returns
   `{accountId, blobId, type, size}`. An unknown account gives 404.
2. Use the blob as an attachment on `Email/set`, or upload a complete
   RFC 822 message and use `Email/import` in the same account.
   Upload alone creates no email and makes no blob downloadable.

For example, replace `UPLOAD_ID` with the returned id in this method call
for `fixtures/jmap-small.toml`.

```json
["Email/import", {
  "accountId": "account-1",
  "emails": {
    "incoming": {
      "blobId": "UPLOAD_ID",
      "mailboxIds": {"mbx-inbox": true},
      "keywords": {"$seen": true}
    }
  }
}, "import"]
```

`Email/import` requires an `emails` object keyed by creation id.
Omitting it, sending null or using another type gives `invalidArguments`.
Use `{}` for an empty import. An optional `ifInState` must be a string
or null. A wrong type gives `invalidArguments` and a stale string gives
`stateMismatch`. Either error prevents the entire import.

Each item needs a `blobId` and at least one mailbox in `mailboxIds`.
You can also set `keywords` and `receivedAt`. Other fields give
`invalidProperties` for that item. To change the subject or body,
edit the message before uploading it.

A missing or foreign upload gives `blobNotFound` for that item.
An optional `receivedAt` must be a UTCDate
and defaults to the fixture delivery anchor. A valid Date header sets
`sentAt`, otherwise it equals `receivedAt`. Import reads address lists
including Cc, Bcc and Reply-To.
Both import and `Email/set` return `id`, `blobId`, `threadId` and `size`
in each created entry. Import preserves the uploaded bytes and blob id.

### Downloads

Use the session template
`GET /jmap/download/{accountId}/{blobId}/{name}?accept={type}`.
Use the returned blob ids rather than constructing them. The server
ignores the requested filename and accept parameter.

| Blob | Response |
|---|---|
| Message | `message/rfc822` with `Content-Disposition: attachment`. `Email/get.size` counts these bytes, as does IMAP `RFC822.SIZE` |
| Body part | Plain text or HTML with the part's media type |
| Attachment | Stored media type and disposition with the stored UTF-8 filename in `filename*` |

Only blobs on JMAP-visible emails in the path account resolve.
Other ids give HTTP 404 with `urn:ietf:params:jmap:error:notFound`.

## Mail writes

For `Email/set` and `Mailbox/set`, check `oldState`,
`newState`, `created`, `updated`, `destroyed` and per-item failures
in `notCreated`, `notUpdated` and `notDestroyed`. A failed item does
not prevent successful siblings from applying.

### Set arguments

All `/set` methods accept the following optional arguments. You can
omit any of them or send null.

| Argument | Value |
|---|---|
| `create` | Object keyed by creation id |
| `update` | Object keyed by record id, with a patch for each id |
| `destroy` | Array of string ids |
| `ifInState` | State token string from a previous read |

A wrong argument type gives `invalidArguments`. A stale state token
gives `stateMismatch`. Both errors reject the entire call before any
changes. For example, sending `"create":[]` also prevents a valid
`update` in that call from taking effect.

### `Email/set` create

A create needs `mailboxIds`. Other supported fields include
`keywords`, `from`, `to`, `cc`, `bcc`, `replyTo`, `sender`, `subject`,
body parts and `header:*` properties. Supply `receivedAt` as a UTCDate.
It defaults to the latest fixture delivery time or a fixed epoch.
`sentAt` (a Date) defaults to `receivedAt`. Use bare ids in `messageId`,
`inReplyTo` and `references`. Omitting `messageId` or sending an empty
list generates `<emailId@saehrimnir.invalid>`.

Use either `bodyStructure` or the flat `textBody`, `htmlBody` and
`attachments` lists. Mixing the forms gives `invalidProperties`.

- In the flat form use at most one `textBody` part (text/plain) and
  one `htmlBody` part (text/html), each with a `partId` and matching
  `bodyValues` entry. Attachments use `blobId`.
- In `bodyStructure`, use a plain or HTML leaf or a
  `multipart/alternative` with plain first and HTML second. To add
  attachments, wrap the body in `multipart/mixed` followed by the
  attachment leaves. A later text/html leaf stays an attachment.
  For attachment-only mixed messages the first leaf must have
  attachment metadata, a non-body media type or an untyped blob.
- A multipart node takes `type` without parameters and `subParts`.
  Each leaf needs exactly one of `partId` or `blobId`. A body leaf
  in the tree can reuse a matching structured body blob from a
  visible email in this account. Give its type with `type` or
  `header:Content-Type`. Only UTF-8 is supported.
- Leaf `type`, `name`, `disposition` and `cid` must be single-line
  strings. A `cid` without disposition implies inline. Unsupported
  metadata such as `language` or `location` gives `invalidProperties`.
  Reusing raw attachment Content-Type, Content-Disposition and
  optional Content-ID requires matching headers and blob on an
  existing attachment.

Attachment blobs resolve against this account's uploads and visible
attachments. Different bytes under one id give `invalidProperties`.
Unresolved ids, including foreign uploads, appear in the `notFound`
list of one `blobNotFound` error. The email is refused.

Unknown properties, `headers` and server-assigned `id`, `blobId`,
`threadId`, `size`, `preview` and `hasAttachment` give
`invalidProperties`. Subjects, addresses and message ids cannot
contain line breaks.

### Writing headers

Use `header:{name}[:as{Form}][:all]`, for example
`header:Disposition-Notification-To:asAddresses` to request a read receipt.

- The value is encoded back to header text by its form - `asRaw`
  verbatim (its leading whitespace and folds kept, with CR and LF
  allowed only in CRLF folds), `asText` (RFC 2047 when not ASCII),
  `asAddresses` / `asGroupedAddresses` (display names quoted),
  `asMessageIds`, `asDate`, `asURLs` - so reading the property back in
  the same form returns what was written. With `:all` the value is an
  array of field instances.
- Stored as ordered extra fields on the Email and rendered after the
  canonical header block, so `Email/get` `header:*`, IMAP `BODY[]`, the
  blob download and Graph `internetMessageHeaders` all carry them.
- Draft replacements may supply one raw `header:{name}` for `From`,
  `Sender`, `To`, `Cc`, `Bcc`, `Reply-To`, `Subject`, `In-Reply-To`, or
  `References`. The mock keeps the raw field for rendering and decodes it
  into the corresponding convenience property. The ordinary constraints
  on the decoded value still apply.
- `Content-*` belongs on body parts. At message level, the mock also
  refuses `MIME-Version`, raw `Date` and `Message-ID`, and unsupported
  forms of convenience headers. Use `sentAt` and `messageId` for those
  two fields.
- One header field named by two properties (two forms of one name,
  in any case) is `invalidProperties`.

The `sender` property writes a Sender header.

### Email/set updates

- `keywords` (full replace, `String[Boolean]`) and
  `keywords/<flag>` (`true` to add, `null` or `false` to remove).
  Keyword member paths match existing keywords case-insensitively.
  Two paths that differ only in the keyword's ASCII case are rejected
  with `invalidPatch`.
- `mailboxIds` (full replace, `String[true]`) and
  `mailboxIds/<id>` (`true` to add, `null` or `false` to remove).
- Anything else is refused per item, with the RFC 8620 §5.3 split
  below.

### `invalidPatch` vs `invalidProperties`

For Email, Mailbox, ContactCard and CalendarEvent patches, escape
`/` as `~1` and `~` as `~0` in each path segment. For example,
`keywords/work~1urgent` sets the keyword `work/urgent`.

`invalidPatch` indicates a malformed patch and has no `properties`
list. It applies to non-object patches, empty path segments, invalid
escapes, overlapping keys such as `keywords` and `keywords/$seen`,
and missing or scalar parents such as `bogus/x` or `keywords/$seen/x`.

`invalidProperties` indicates a well-formed patch with invalid content.
Examples include an unknown field, an immutable property such as
`subject`, a server-set counter such as `totalEmails` or a non-boolean
keyword value like `"yes"`.

CalendarEvent and ContactCard updates also reject unsupported
properties with `invalidProperties`. See [calendar writes](jmap-calendar.md)
and [contact writes](jmap-contacts.md).

On create, import or full replacement, supply `keywords` and
`mailboxIds` as objects. True includes a member and false omits it.
Any other member value, including null, gives `invalidProperties`.
Omit `keywords` on create or import for an empty set. Sending null
instead of an object gives `invalidProperties`. Individual member
paths accept either null or false to remove a member.

Full keyword maps collapse ASCII case variants after dropping false
members. A replacement keeps the first existing spelling for a retained
keyword, so echoing the lowercase map preserves a mixed-case category.
For a new keyword, the first true key in sorted key order supplies the
stored spelling. Scripted replacements retain the authored spellings.

### `mailboxIds` can never end up empty

A create, import or patch must leave the email in at least one
mailbox. An empty or all-false map fails. Removing the last member
fails too. Move an email in a single patch, for example
`{"mailboxIds/mbx-inbox":null,"mailboxIds/mbx-archive":true}`.
The server checks membership after applying the entire patch.

Failures leave that email unchanged. Look for `invalidProperties` in
`notCreated` or `notUpdated`. This is the relevant part of the response
for a failed update.

```json
{"notUpdated": {"email-001": {
  "type": "invalidProperties",
  "properties": ["mailboxIds"]
}}}
```

The `properties` list names the offending field or path, for example
`keywords/$seen` for a bad member value. It can be absent when the
whole object is invalid. The same membership check applies to
[submission success actions](#submission-success-actions).

### Mailbox/set

Create requires a string `name`. Update it to rename the mailbox.
Both operations also support these properties.

| Property | Value | Default on create |
|---|---|---|
| `parentId` | Mailbox id or null for a top-level mailbox | null |
| `role` | A [mailbox role](#mailboxget) or null | null |
| `sortOrder` | Integer from 0 through 2147483647 ([RFC 8621 section 2](https://www.rfc-editor.org/rfc/rfc8621.html#section-2)) unless [`quirks.jmap.out_of_range_sort_order`](#server-quirks) is enabled. On update, null resets it to 0 | 0 |
| `isSubscribed` | Boolean | true |

Wrong types, unknown fields and server-set fields such as `totalEmails`
give `invalidProperties` for that mailbox. **Omit `shareWith`**, even
when clearing other properties. The mock does not support JMAP mailbox
sharing. Sending `shareWith` (including null), `shareWith/<id>` or
`shareWith/<id>/<right>` gives `invalidProperties` and rejects the
whole item, including any rename in the same patch.

- `mailboxHasEmail` blocks deletion while any member remains. This
  includes messages hidden by IMAP `\Deleted`, so a mailbox reporting
  zero messages can still require expunging first.
- `mailboxHasChild` blocks deletion if any child survives. Deleting
  both in the same call works when the child can be removed. The
  response lists children before parents.
- A non-null `parentId` must name another mailbox in the account. A
  call may swap parent and child if the final tree has no cycle.
  Parent changes that would leave a cycle get `invalidProperties`
  naming `parentId`.
- The final tree must have unique sibling names, roles and protocol
  paths. A name freed in the same call can be reused. If the final
  tree conflicts, operations are judged in order against the results
  of earlier accepted operations. Conflicting items get
  `invalidProperties`.

Generated ids use `mock-email-<n>`, `mock-mailbox-<n>`,
`mock-event-<n>` and `mock-contact-<n>`. The server skips previously
issued ids even after deletion. A change script can deliberately
reuse an id. Reset restores the initial counters.

### Account scoping

An update or destroy targeting another account's record gives
`notFound`. A missing or foreign container gives `invalidProperties`
on the membership field. For email updates the check applies to the
final set, so removing a nonexistent membership works as long as the
email still has a valid mailbox.

Calendar events and contact cards must each belong to exactly one
container. A move within the account is an update in JMAP changes.
See [calendars](jmap-calendar.md) and [contacts](jmap-contacts.md)
for the corresponding patches.

### Creation references

Use `#<creationId>` to refer to a successful create earlier in the
same request, as in the [submission example](#submissions).
`Email/set`, `Mailbox/set`, `CalendarEvent/set`, `ContactCard/set`,
`Email/import` and `EmailSubmission/set` contribute to the same map.
A reused name resolves to its most recent successful create. Supply
`createdIds` on the request to seed the map and receive it back.
Send `createdIds: {}` to get just this request's creations.

- Email, Mailbox, CalendarEvent and ContactCard resolve references
  in update keys and destroy entries. An unknown reference gives
  `notFound`. Use literal ids for Identity and EmailSubmission updates
  and destroys.
- References in `parentId`, `mailboxIds`, `calendarIds`,
  `addressBookIds` and submission `emailId` or `identityId` must resolve
  to valid targets or the item gets `invalidProperties`. Mailbox creates
  in one call can name a parent created in that call. Cycles fail.
- Submission success actions use `#<submissionCreateId>` for a create
  and the submission id for an update or destroy.

The separate result-reference syntax works only for the submission
email id. Instead of `"emailId":"#draft"`, the example can use
`"#emailId":{"resultOf":"compose","name":"Email/set","path":"/created/draft/id"}`.
The server looks up the earlier call id and reads a string at the JSON
pointer, without checking `name`. Avoid general result references like
`#ids` on `Email/get`. Without an explicit `ids` field that call lists
all messages.

## Identities

Use `urn:ietf:params:jmap:submission` for `Identity/get`,
`Identity/changes` and `Identity/set`. Every account supports it.
`Identity/get` lists the request account's identities or fetches by id.
`Identity/set` accepts updates to `name`, `textSignature`,
`htmlSignature` and `replyTo`, and returns successful ids in `updated`.

The [fixture's sending identities](../fixture-format.md) (`[[send_as]]`)
are also visible through Gmail `sendAs`. Each account has at least its
own address. Several identities can share an address, so select by id.

- `Identity/get` returns each requested id once. An unknown or foreign
  id appears in `notFound`. Use `properties` to narrow the response.
  The id is always present. The three string fields above default to
  `""`, `replyTo` defaults to null, `bcc` is always null and `mayDelete`
  is false. For more than 500 identities, request batches by id.
- `Identity/set` refuses creates and deletion of existing identities
  with `forbidden`. Unknown update or destroy ids give `notFound`.
  Mistyped `create`, `update`, `destroy` or `ifInState` arguments give
  method-level `invalidArguments`. Nested paths give `invalidPatch`.
  Changing `id`, `email` or `mayDelete`, setting a string field to null
  or sending unknown properties gives `invalidProperties`. A non-null
  `bcc` gives `forbidden`.
- `Identity/changes` reports updates only. An unchanged update still
  appears in the set response's `updated` but leaves the account state
  unchanged. Empty and absent strings count as equal.

### Sender checks

Each submission create needs a valid `identityId` for that account.
An absent, invalid or foreign id gives per-item `invalidProperties`.
No success action runs for a refused creation.

- The identity must cover every mailbox in every From header of the
  actual message. An uncovered or missing From gives `forbiddenFrom`.
  A matching Sender header cannot substitute for From.
- An explicit `envelope.mailFrom.email` must also match the identity
  or the item gets `forbiddenMailFrom`. An empty reverse path works.
- Matching uses SMTP mailbox syntax. The domain ignores ASCII case
  and the unquoted local part must match exactly. Thus `alias@x`
  covers `"alias"@x`. A bare `*@domain` permits any mailbox at that
  domain, while `"*"@domain` names one literal mailbox. Address
  literals must follow RFC 5321. For example, `a@[x]` fails.
- A known parsing limitation affects `Name <"a>b"@x>`. The first
  `>` ends the address early and the submission gets `forbiddenFrom`.
  The bare `"a>b"@x` works.

## Submissions

Use `EmailSubmission/set` to submit a visible email with a matching
identity from the same account. For example, with `fixtures/jmap-small.toml`,
read `Identity/get` and replace `IDENTITY_ID` with the id for
`test@example.com`. Send the following two calls together in
`methodCalls`, listing the core, mail and submission capabilities.

```json
[
  ["Email/set", {
    "accountId": "account-1",
    "create": {
      "draft": {
        "mailboxIds": {"mbx-inbox": true},
        "from": [{"email":"test@example.com"}],
        "to": [{"email":"reader@example.com"}],
        "subject": "Test",
        "textBody": [{"partId":"p","type":"text/plain"}],
        "bodyValues": {"p":{"value":"Hello"}}
      }
    }
  }, "compose"],
  ["EmailSubmission/set", {
    "accountId": "account-1",
    "create": {"send":{"emailId":"#draft","identityId":"IDENTITY_ID"}},
    "onSuccessUpdateEmail": {"#send":{"mailboxIds":{"mbx-archive":true}}}
  }, "submit"]
]
```

Expect a created email, a final submission, and an implicit `Email/set`
result for the move to Archive. Check all three results. A failed move
does not undo a successful submission. There is no SMTP transaction,
automatic Sent copy or recipient delivery. Use `onSuccessUpdateEmail`
to file a copy in a fixture's Sent mailbox.

### Inspect submissions

`EmailSubmission/get` lists the account's submissions when `ids` is
absent or null. An id array returns each requested id once, including
in `notFound`. Use `properties` to narrow the response. The server
always includes `id` and refuses unknown properties with
`invalidArguments`.

`EmailSubmission/query` can check for pending or final submissions of
an email using `emailIds` and `undoStatus` filters. The query walks the account's
submission ledger in creation order by default. Filters accept nested
`AND`, `OR` and `NOT` (`NOT` matches when none of its children match).
Conditions accept `identityIds`, `emailIds`, `threadIds`, `undoStatus`,
`after` and `before`. All keys in a condition must match, and an empty
condition matches every row. `after` is inclusive and `before` is
exclusive, both comparing UTCDate bounds to the stored `sendAt` at full
precision. Every branch is validated before evaluation. Malformed
filters return `invalidArguments` and unsupported condition keys return
`unsupportedFilter`. The query sorts by `emailId`, `threadId` and
`sentAt` in comparator order, retaining ledger order for ties. The
`sentAt` comparator uses the row's `sendAt` instant, including scheduled
holds. Anchors resolve against the filtered, sorted result set. Its query
state is the submission revision and `canCalculateChanges` is false.

Each submission has `id`, `identityId`, `emailId`, `threadId`, `envelope`,
`sendAt` and `undoStatus`. `deliveryStatus` is null. `dsnBlobIds` and
`mdnBlobIds` are empty. The created entry includes `id`, `threadId`,
`sendAt` and `undoStatus`. Ids are `submission-<n>` per account. You
can submit one email multiple times. Fixture reset clears submissions.

### Envelopes

An explicit `envelope` needs a `mailFrom` address and a `rcptTo` array
of addresses. Each address needs a single-line `email` string. Optional
`parameters` can be null or a map of strings to strings or null.
Angle brackets are allowed only inside a valid mailbox such as
`"a>b"@x`. Do not wrap addresses in SMTP path brackets. A malformed
envelope gives `invalidProperties` on `envelope`. See [sender checks](#sender-checks).

Omit the envelope or send null to derive it from the message.

- The sender candidate is the first address of the last Sender field,
  or of the last From field if Sender is absent. If it fails the identity
  check, the server uses the identity address. For a wildcard identity
  it uses the first address of the last From field or the first From
  mailbox available.
- Recipients include To, Cc and Bcc in header order. For duplicate
  mailboxes the first spelling wins. Domain case is ignored, local
  part case matters, and non-mailbox strings compare exactly. Derived
  recipients that fail the explicit address rule give
  `invalidRecipients` with a list of failing addresses. An empty
  recipient list in either form gives `noRecipients`.

### Scheduling and cancellation

Submission state is a separate `<seed>.sub<n>` revision per account.
Each set that changes submissions moves it once. Use this state for
`ifInState`. A mismatch gives `stateMismatch` without changes.

For a scheduled submission, include a parameter in
`envelope.mailFrom.parameters`, for example `{"HOLDFOR":"3600"}`.

| Parameter | `sendAt` | `undoStatus` |
|---|---|---|
| None or `holdfor: "0"` | Email's `receivedAt` | `final` |
| `holdfor`, positive whole seconds up to 31536000 | `receivedAt` plus the interval | `pending` |
| `holduntil`, RFC 3339 timestamp | Supplied instant | `pending` |

Names ignore ASCII case. Invalid values, using both parameters or
repeating one with different case gives `invalidProperties` naming
`envelope`. Pending submissions remain pending even past the release
time. The only supported change is `{"undoStatus":"canceled"}`.
Canceling an already canceled submission succeeds unchanged. A final
one gives `cannotUnsend`. Other changes give `invalidProperties`.
Destroy removes the submission only. Unknown ids give `notFound`.
To reschedule, cancel and submit a replacement.

### Submission success actions

Supply `onSuccessUpdateEmail` as a map of patches and
`onSuccessDestroyEmail` as an array of strings. Omission and null
are allowed. Invalid argument shapes give method-level
`invalidArguments` before writes. Use `#<creationId>` for a submission
create or the literal submission id for an update or destroy. Keys
without a matching successful operation are ignored with a warning
on stderr.

The server judges all submission operations against the starting
state, then runs the requested email actions together. A held send
therefore files immediately if requested. Canceling does not undo it.
For each email a destroy wins over patches. Otherwise all patches
apply in key order or none apply. A non-object patch gives
`invalidPatch` on the email.

If either argument is non-null, check the implicit `Email/set` after
the submission response under the same call id. It has its own email
state pair and reports each affected email once. A missing email gives
`notFound` in `notUpdated` or `notDestroyed`. A failed action leaves the
successful submission intact. `EmailSubmission/changes` returns
`unknownMethod`.
