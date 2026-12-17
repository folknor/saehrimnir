# Ratatoskr's JMAP client surface

This document describes the JMAP behavior Sæhrimnir supports for
ratatoskr.

## Connection

- The client opens the session by calling `Client::connect(&jmap_url)`
  directly with whatever URL is in the account row's `jmap_url` column.
  No `.well-known/jmap` probe in the ratatoskr path. **v0 mock does
  not need a `.well-known` route**; the configured endpoint is hit as
  the session URL.
- Auth is bearer (OAuth) or basic. v0 ignores credentials entirely;
  the listener accepts any header.

## Session resource

What ratatoskr reads off the session object:

- `session.accounts()` - iterated; one account is enough.
- `account.is_personal()` - must be `true` for the only account, or
  the shared-account branches fire.
- `account.name()` - supplies the owner-email fallback described under
  "Principals". Fixture account names are email addresses.
- `session.has_capability("urn:ietf:params:jmap:principals")` - level
  ONE of the shared-mailbox owner-email gate. The client makes NO
  owner-email plan at all without it, not even the name fallback, so a
  shared mailbox's owner address comes back as nothing. **Advertised.**
  See "Principals" below.
- The default account id (used when method calls don't specify an
  override) comes from `request.default_account_id()`, populated from
  the session's `primaryAccounts["urn:ietf:params:jmap:mail"]`.

Capabilities the session MUST advertise:

- `urn:ietf:params:jmap:core`
- `urn:ietf:params:jmap:mail`
- `urn:ietf:params:jmap:calendars` - advertised iff the fixture
  carries any `[[calendar]]` entry. Pulls the client into the
  calendar sync flow through `sync_calendars`.

- `urn:ietf:params:jmap:principals` - advertised unconditionally.
  Principals are a property of the server, not of what the fixture
  declares, and every fixture has at least one account with an owner.
- `urn:ietf:params:jmap:submission` - advertised with a non-zero
  `maxDelayedSend` in each account's `accountCapabilities`. The primary
  Submission account's window enables scheduled send. Draft send also
  checks the draft owner's window, and rescheduling uses the window of
  the account that owns the submission.
- `urn:ietf:params:jmap:websocket` - advertised (push landed).

The client tolerates missing capabilities; it just won't take those
code paths.

## Method calls invoked during initial sync

In order, every method `jmap_initial_sync` reaches:

1. Open/discovery: `Mailbox/get` (no ids, or `properties: [id, name]`)
   plus an empty-ids `Email/get` for the state tokens, then
   `Mailbox/changes` against the discovered state.
2. Mailbox inventory: `Mailbox/query` paged exactly like the
   `Email/query` walk below (see "`Mailbox/query` shape"), each page
   followed by a `Mailbox/get` of that page's ids. A server without
   `Mailbox/query` answers `unknownMethod`, which the client treats as
   a capability change and terminates the whole sync.
3. `Email/query` in a loop until a page returns an EMPTY ids array.
   Per call: no filter for the primary account (`{ "inMailbox": id }`
   only on a legacy per-mailbox foreign scope), sort
   `[{"property": "receivedAt", "isAscending": false}]`, `limit`.
   The first page sends `position: 0`; every later page instead sends
   `anchor: <last id of the previous page>` + `anchorOffset: 1`
   (RFC 8620 section 5.5) so churn behind the cursor cannot shift the
   window. The client rejects a continuation that repeats the anchor.
4. `Email/get` for each page of ids, with `id`, `mailboxIds`, `threadId`,
   `blobId`, `size`, `keywords`, `messageId`, `references`, `inReplyTo`,
   and `receivedAt`. The query page limit is the account's
   `maxObjectsInGet`.
5. `Email/get` once more with empty ids - called by `get_email_state`
   purely to read a state token. **Mock must return a `state` field
   even when no ids were requested.**

Then unconditionally (but they won't fire if the session is shaped
right):

6. `discover_shared_accounts` - iterates `session.accounts()`, skips
   `is_personal=true`. With one personal account, nothing happens.
7. Shared-account owner-email resolution uses the session principals
   capability to plan a lookup or name fallback per foreign account.
   See "Principals" below.
8. `jmap_contacts_initial_sync` - fails soft, just logs a warning.
   Plan 2 can ignore.
9. Calendar sync flows through a separate `CalendarRuntime` (the
   JMAP arm calls `sync_calendars`); see "Calendar surface" below.

## `Email/get` property list

The standard RFC 8621 §4.1 properties:

```
id, blobId, threadId, mailboxIds, keywords, size, receivedAt,
messageId, inReplyTo, references, sender, from, to, cc, bcc,
replyTo, subject, sentAt, hasAttachment, preview, textBody,
htmlBody, attachments
```

The mock always emits that full set; the `properties` list is not
projected. `messageId` / `inReplyTo` / `references` are the parsed
MessageIds form (RFC 8621 §4.1.2.5), so bare ids without angle
brackets, whatever spelling the fixture stores. `sender` is
`header:Sender:asAddresses` by definition (§4.1.4); the Email has no
Sender slot, so it is read from the assembled header block (`null`
when the message has no Sender field). The current client requests no
custom `header:*` property on any `Email/get` (the legacy ratatoskr
client asked for `header:List-Unsubscribe:asText` and two siblings, a
form RFC 8621 §4.1.2.2 forbids on an RFC 2369 list header). Its only
header use is writing `header:Disposition-Notification-To:asAddresses`
on an `Email/set` create (see "`Email/set` create" below).

For a structured draft replacement, the client requests `headers` and
`bodyStructure`. The first is the ordered message header list, with raw
values including leading whitespace and folds. The second walks the
shared MIME tree. Its root carries the message headers, nested parts
carry their MIME headers, and the leaves use the same part and blob ids
as `textBody`, `htmlBody`, and `attachments`. Multipart nodes have null
part and blob ids. The mock emits both properties on request. Raw
overrides return null for `bodyStructure` until raw MIME projection
lands.

A message carrying IMAP `\Deleted` (the fixture keyword `$deleted`) is
not visible over JMAP at all (RFC 8621 §4.1.1, a MUST): see
"IMAP `\Deleted` is invisible to JMAP" below.

Custom header properties (`header:{name}[:as{Form}][:all]`,
`src/jmap_headers.rs`) are served when, and only when, `properties`
names them; none is emitted unrequested:

- Every requested header property is validated before any id is
  looked at, even for an empty `ids`: the syntax, a known form
  (`asRaw` / `asText` / `asAddresses` / `asGroupedAddresses` /
  `asMessageIds` / `asDate` / `asURLs`, `Raw` when omitted), and the
  form being one §4.1.2 permits on that header (e.g. `asURLs` on
  `List-Unsubscribe`, never `asText`). A `properties` that is not an
  array of strings, or any bad header property, is `invalidArguments`.
- The response key is the property exactly as requested; the header
  name matches case-insensitively. The last instance is served, or all
  of them in order with `:all`. An absent header is `null` (`[]` with
  `:all`).
- Values are read from the ASSEMBLED message's header block, the bytes
  IMAP `BODY[HEADER]` and the `blob-<id>` download serve. For an
  ordinary fixture email that block is rendered from the canonical
  fields, so the parsed forms agree with the convenience properties.
  For a raw message (`body_raw_bytes`, `Email/import`,
  `POST /test/email`, every raw delivery) it is the raw block, while
  `from` / `subject` / ... stay canonical - the raw-bytes escape hatch
  in `reference/fixture-format.md`.
- `asRaw` keeps the leading whitespace and internal folds and drops the
  final CRLF; `asText` unfolds, decodes RFC 2047 words, trims and
  NFC-normalises. The typed decoding is `mail-parser`'s
  `HeaderForm::parse`.

`size` is the octet count of the assembled message (what the
`blob-<id>` download serves and IMAP reports as `RFC822.SIZE`),
derived at read time; a fixture cannot author it. The `created`
entries of `Email/set` and `Email/import` (`id`, `blobId`, `threadId`,
`size`) are read off the stored email, so they agree with `Email/get`.

`Email/import` projects Cc, Bcc and Reply-To mailbox lists from the
uploaded message. A valid Date header supplies `sentAt`. A missing or
invalid Date falls back to `receivedAt`. Import honors the supplied
`receivedAt` and rejects a stale `ifInState`. Import stores the
uploaded octets verbatim and keeps the upload blob id in both the
created response and `Email/get`. That id downloads the stored message
under the importing account. Parsed MIME parts are available in `bodyStructure`,
`textBody`, `htmlBody` and `attachments`.

`fetchTextBodyValues` / `fetchHTMLBodyValues` are sent as arguments
on the `Email/get` call (see RFC 8621 §4.2.2). Both are `true` for
ratatoskr's path. The mock also honours the non-RFC spelling
`fetchHtmlBodyValues` it historically read.

Body lists: `textBody` holds the plain leaf (`<id>:text`, blob
`blob-<id>-text`) when one is stored and `htmlBody` the HTML leaf
(`<id>:html`, blob `blob-<id>-html`) when one is stored; each list is
empty otherwise. This departs from RFC 8621 §4.1.4's suggestion of
listing a lone leaf in both, deliberately: the client reads each list's
values without checking `type`, so the RFC fallback would hand it HTML
as plain text. A message with neither stored serves an empty plain
leaf. A raw-bytes email serves its whole raw block as the plain value.
Each body blob downloads exactly the value (and size) its list
reports. Every generated blob id names one email's bytes: the
fixture never holds an email id or attachment blob id that would make
two of them spell the same string (`reference/fixture-format.md`
"Generated blob ids").

## What ratatoskr reads off `Email/get` responses

What ratatoskr reads per email:

- `id` - required, errors if missing.
- `threadId` - required, errors if missing.
- `from` - ordered array of `{name, email}`.
- `to`, `cc`, `bcc`, `replyTo` - arrays of `{name, email}`.
- `subject`, `preview` - strings, both optional.
- `sentAt`, `receivedAt` - RFC3339 strings per RFC 8621 §4.1.1
  (`receivedAt` is `UTCDate`, "Z"-suffixed; `sentAt` is `Date`, which
  may carry an offset but the mock emits the "Z"-suffixed UTC form
  since fixture timestamps are UTC). `date` defaults to `sentAt`,
  falls back to `receivedAt`. `internalDate` is `receivedAt`.
- `keywords` - map; `$seen` -> read, `$flagged` -> starred. Non-`$`
  keys become user category labels.
- `mailboxIds` - map of mailbox id to `true`.
- `hasAttachment`, `size` - direct.
- `messageId`, `references`, `inReplyTo` - arrays of strings; joined
  with spaces for DB storage.
- `textBody`, `htmlBody` - arrays of `EmailBodyPart`. Each has
  `partId` and `type`. Parts with `type: "text/x-amp-html"` are
  **skipped** by the client (`parse.rs`).
- `bodyValues` - map keyed by `partId`, value
  `{ "value": "<body string>" }`. Client looks up by `partId` from
  the `textBody`/`htmlBody` arrays.
- `attachments` - array of `EmailBodyPart`. Reads `blobId` (required),
  `name`, `type`, `size`, `cid`, `disposition`. `disposition: "inline"`
  marks inline attachments.

## What ratatoskr reads off `Mailbox/get` responses

What ratatoskr reads per mailbox:

- `id` - required.
- `name` - string, falls back to `"(unnamed)"`.
- `role` - enum. Recognized values:
  `inbox, archive, drafts, sent, trash, junk, important`.
  Anything else stringifies to `"other"` and is treated as a generic
  user folder.
- `parentId` - optional string; resolved against the mailbox list to
  build the parent label id.
- `myRights` - object with these booleans:
  `mayReadItems, mayAddItems, mayRemoveItems, maySetSeen,
   maySetKeywords, mayCreateChild, mayRename, mayDelete, maySubmit`.
- `isSubscribed` - boolean.
- `state` - top-level on the response, NOT per-mailbox. Returned by
  the wrapping `Mailbox/get` response.

Counts (`totalEmails`, `unreadEmails`, etc.) and `sortOrder` are not
read by the parser, but the mock still emits them. Either way works.
The counts follow RFC 8621 §2.1 over the JMAP-visible emails: unread
means neither `$seen` nor `$draft`; `unreadThreads` counts a thread
with a member in the mailbox when ANY email of that thread is unread,
wherever it is filed, except that an email only in the Trash-role
mailbox does not make a thread unread for another mailbox, and only an
email in Trash does for Trash.

## `Email/query` shape

What ratatoskr sends:

- `accountId` - defaulted to the session's primary mail account.
- `filter` - omitted in primary and account-wide foreign inventory.
  A legacy per-mailbox foreign scope sends `inMailbox`. Per RFC 8621
  §4.4.1, `after`/`before` filters are `UTCDate` strings (RFC3339, "Z"-suffixed,
  e.g. `"2026-01-15T11:00:00Z"`). The mock parser also accepts a
  unix-seconds integer for legacy callers. The string form is held to
  RFC 8620 §1.4 exactly - upper-case `T` and `Z`, `Z` only (`+00:00`
  is the same instant but not a `UTCDate`), a fraction only when
  non-zero and without trailing zeros - else `invalidArguments`; the
  fraction is compared at full precision. `after` is inclusive
  (`receivedAt >= after`); `before` is exclusive (`receivedAt < before`).
  `inMailbox` selects mail in the named mailbox. Search conditions and
  operators are described below.
- `sort` - the client's inventory walk and search both send
  `[{ "property": "receivedAt", "isAscending": false }]`. The mock
  honours the RFC 8621 §4.4.2 comparators its fixture data carries:
  `receivedAt`, `sentAt`, `size`, `from` / `to` (first address's name,
  else its email), `subject` (base subject: leading `Re:` / `Fw:` /
  `Fwd:` and trailing `(fwd)` stripped; RFC 5256 `[blob]` prefixes are
  not), `hasKeyword`, `allInThreadHaveKeyword`,
  `someInThreadHaveKeyword` (all three require `keyword`; the thread
  forms look at every email of the thread in the account, not just the
  filtered set). The common comparator rules below apply to
  `from`, `to`, and `subject` as the text keys. `id` ascending is
  always the final tiebreak. A missing keyword for a keyword
  comparator returns `invalidArguments`. **With no `sort`
  the order is `receivedAt` descending, `id` lexicographic tiebreak**,
  the same order the client's explicit comparator yields.
- `position` - `0` on the FIRST page only. Later pages omit it in
  favour of the anchor pair below.
- `anchor` / `anchorOffset` - every page after the first anchors on
  the previous page's last id with `anchorOffset: 1` (RFC 8620
  section 5.5: the window starts at the anchor's index in the current
  result set plus the offset; anchor overrides position).
- `limit` - the account's `maxObjectsInGet`, floor 1.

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
queries serve the requested limit as-is.

All five queries accept a comparator array or null for `sort`. A comparator requires a string `property`.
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

What the client reads off the response:

- `ids` - array of email ids.
- `queryState` - NOT pinned: ordinary delivery moves it, and the
  anchor (not the state) is what keeps the walk coherent.
- Loop terminates when `ids` comes back EMPTY (not on a partial
  page - a partial page still advances the anchor and re-queries).
- A page that contains the previous page's anchor id ends the walk
  with a contract violation. `anchorOffset: 1` must exclude that id.

So the mock must:
- Honor `position` and `limit`, AND honor `anchor`/`anchorOffset` -
  an unknown anchor is a hard `anchorNotFound` error, never a silent
  fallback to `position`.
- Return a stable `queryState` while the fixture is unmutated.
- Return an empty `ids` array once the anchor is the last match, so
  the loop exits.

### Search-filtered `Email/query`

Search operates on JMAP-visible emails in the requested account. The
supported search conditions are `from`, `to`, `cc`, `bcc`, `subject`,
`body`, `text`, `hasAttachment`, and `hasKeyword`, alongside the
inventory conditions above. Recipient search sends an OR over `to`,
`cc`, and `bcc`. An object's condition keys are ANDed. Operators may
nest: `AND` requires every child to match, `OR` requires any child to
match, and `NOT` requires that no child match. An empty condition object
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

Both search modes page by `position` and `limit`, request
`calculateTotal: true`, and pin `queryState` across continuations. Thread
search sets `collapseThreads: true`: after filtering and sorting, the
first matching Email id represents each thread. The resulting list
determines totals, positions and anchors. Anchoring on a collapsed-away
id returns `anchorNotFound`. A missing or null `collapseThreads`
defaults to false.

The session advertises no Cyrus attachment-name capability. The client
verifies attachment names through `Email/get` body structure and residual
`Email/query` calls. `attachmentName` and `inThread` return `unsupportedFilter`.

Set `[jmap] stalwart_jmap = true` in a fixture to advertise `urn:stalwart:jmap`
in the session's top-level capabilities. A query using `sentBefore` or
`sentAfter` must list that capability in the request's `using` array.
Without it those conditions return `unsupportedFilter`. Requesting the
capability on a session where it is disabled returns an HTTP 400
`unknownCapability` problem before any calls run. Both filters take
`UTCDate` bounds. The mock floors each bound and the message's `sentAt` to
the containing Unix second. Equality matches neither condition. Standard `after` and `before` still compare `receivedAt`.

## `Mailbox/query` shape

What the client's mailbox inventory sends: `accountId`, `sort`
`[{"property": "sortOrder", "isAscending": true}, {"property": "name",
"isAscending": true}]`, `limit` = the account's `maxObjectsInGet`,
`position: 0` on the first page and `anchor` (previous page's last id)
+ `anchorOffset: 1` on every later page, ending on an empty `ids` page.
Same anchor-overrides-position and re-served-anchor rules as
`Email/query`.

What the mock serves (RFC 8621 section 2.3 over RFC 8620 section 5.5):

- Account-scoped; unknown account -> `accountNotFound`.
- `FilterCondition` keys `parentId` (string or null = top level),
  `name` (case-insensitive substring), `role` (string or null = no
  role), `hasAnyRole`, `isSubscribed`, AND-ed within a condition;
  `FilterOperator` `AND` / `OR` / `NOT` nest arbitrarily. A missing or
  null filter matches every mailbox. Malformed operators and wrong
  value types for known conditions return `invalidArguments`. Unknown
  condition keys return `unsupportedFilter`. Every branch of a valid
  operator is parsed before matching, including branches that would
  short-circuit during evaluation.
- Comparators `sortOrder` (absent sortOrder sorts as 0, matching what
  `Mailbox/get` emits), `name` (uses the common text collations, with
  a raw-byte tiebreak for the default), and `parentId` (opaque id).
  The final tiebreak is `id`.
- `sortAsTree` (depth-first, parent before children, siblings in
  comparator order; a mailbox whose parent is outside the account is a
  root) and `filterAsTree` (a mailbox is dropped when any ancestor
  fails the filter) are both implemented.
- `position` (negative counts back from the end, clamped at 0),
  `anchor` + `anchorOffset` (unknown anchor -> `anchorNotFound`),
  `limit` (absent = all; capped at 256 with the capped `limit` echoed),
  `calculateTotal`.
- Response: `accountId`, `queryState` (the account's state token),
  `canCalculateChanges: false`, `position` (resolved start), `ids`,
  `total` only when asked.
- `Mailbox/queryChanges` and `Email/queryChanges` always answer
  `cannotCalculateChanges` (no query history is kept, and both `/query`
  responses say `canCalculateChanges: false`). The client's sync never calls
  either: it refuses a query scope before the wire.

## Identities

`Identity/get`, `Identity/changes`, `Identity/set` (RFC 8621 §6),
served by `src/jmap_identity.rs`. They ride
`urn:ietf:params:jmap:submission`, which every account advertises, so
the client does issue them against the mock. Reached by:

- `identities_list` (settings): `Identity/get` with `properties`
  `id, name, email, replyTo, textSignature, htmlSignature`, no `ids`.
- `sending_identities`: every send reads the submission account's
  identities once, before any write - by id when the caller named an
  identity, else the full listing (`properties` `id, name, email`, no
  `ids`). A send through a shared / delegate account reads the FOREIGN
  account's identities against that account's id.
- `primary_sending_identity`: a scheduled send that names an identity
  id but no From issues a by-id `Identity/get`.
- `identity_update`: `Identity/set` `update` of `name`,
  `textSignature`, `htmlSignature`, `replyTo`; it requires the id in
  `updated` (silence is an unanswered write).

Every `EmailSubmission/set` create the client sends carries an
`identityId`, chosen on the CLIENT side and never by row order: an
explicitly selected identity wins; else a structured send takes the
identity covering its From (exact before wildcard, then by id), and a
raw-MIME send the one covering every From author, else its single
Sender; else the account's default - the identity whose address is one
of the user's own discovered addresses, else the account's only
concrete identity. Anything else is ambiguous and refused before any
write (`Unsupported(IdentitySelection)`). A full listing the server
refuses as `requestTooLarge` cannot be paged (JMAP has no
`Identity/query`) and refuses `Unsupported(IdentityListingTooLarge)`;
`fixtures/jmap-many-identities.lua` stages such an account. The client
compares addresses as addr-specs the way the mock does (below). A From
no identity covers still goes out under the default identity, and the
server's `forbiddenFrom` is the expected answer. On `OnBehalfOf` the
From stays the caller's author and Sender names the user's own
address. Structured sends normally carry an explicit envelope
following From (one with no recipients leaves it to the server); a raw
read receipt (top-level `multipart/report` with report-type
`disposition-notification`) carries one with an EMPTY `mailFrom.email`
and RCPT TO from its own To, Cc and Bcc; other raw sends leave the
envelope to the server.

Mock contract:

- Identities are the fixture's sending identities (`[[send_as]]`,
  `reference/fixture-format.md`), the same rows Gmail `sendAs`
  serves. Every account has at least its own address as a row (the
  loader requires the account name to be a concrete mailbox), so every
  account holds one concrete primary identity. Several rows
  may spell one mailbox (`sales@x`, `"sales"@x`): personas of one
  address, the ambiguity a client's default-identity choice has to
  refuse.
- Every property is returned unless `properties` narrows it (`id`
  always). `name` / `textSignature` / `htmlSignature` default to `""`,
  `replyTo` is `null` when unset, `bcc` is always `null`,
  `mayDelete` is always `false`. `state` is the account's token.
- Lookups are scoped to `accountId`: another account's identity id is
  `notFound` to get and to set.
- `Identity/get` answers a repeated id once.
- `Identity/set`: every `create` and a `destroy` of an existing
  identity are per-item `forbidden` (rows are fixed by the fixture); a
  `destroy` or `update` of an id not in the account is `notFound`. A
  wrongly-typed `create` / `update` / `destroy` / `ifInState` is a
  method-level `invalidArguments`. `update` patches only top-level
  properties (a pointer inside one is `invalidPatch`); `id` / `email` /
  `mayDelete` may be echoed unchanged but a changed value is
  `invalidProperties`, as is a `null` string property or an unknown
  property. A non-null `bcc` is `forbidden` (no slot to store it). A
  real change advances the account state; an update that changes
  nothing is still reported in `updated` but leaves
  `oldState == newState`. An empty string and an absent value are one
  state.
- The session limits and `maxChanges` apply here as on every other
  method (see "Advertised limits"): an account with more identities
  than `maxObjectsInGet` answers a listing without `ids` with
  `requestTooLarge`, never a truncated list, while a by-id read still
  works.
- `Identity/changes` reports only `updated` (rows are never created or
  destroyed at runtime); unknown / evicted `sinceState` is
  `cannotCalculateChanges`.
- `EmailSubmission/set` requires an `identityId` (RFC 8621 §7) and
  resolves it against these rows for the request's account: an
  omitted, unknown, cross-account, `null` or non-string value is a
  per-item `invalidProperties` naming `identityId`, refused before any
  `onSuccess*` action can file or destroy the email. A `#creationId`
  value resolves through the request's creation ids first (RFC 8620
  §5.3), and the row stores the resolved id.
- The submission is also checked against that identity's address
  (RFC 8621 §7.5 / §9.6), after `identityId` and before any
  `onSuccess*` action:
  - every From mailbox of the message - every From field and every
    mailbox in it, read from the ASSEMBLED header block, so a raw
    message is judged by the bytes it sends - must be one the identity
    may send as, else `forbiddenFrom`. A message with no From fails.
    `Sender` is not consulted: From names the author, which is what the
    identity has to cover. The client's foreign on-behalf-of send keeps the
    caller's From while naming the foreign identity, so a From that is
    not the foreign identity's address is refused here, as a real
    server enforcing the rule would.
  - an explicit `envelope.mailFrom.email` must be one the identity may
    send as, else `forbiddenMailFrom`; the empty reverse-path is
    allowed. An omitted or `null` envelope is derived by the
    server (see "Submissions"), which refuses only a derived recipient
    the explicit rule below would refuse (`invalidRecipients`). A malformed envelope - not
    an object, an Address without a single-line string `email`, an
    `email` holding `<` or `>` that is not a mailbox (a bracketed
    SMTP path; `"a>b"@x` is fine, `"a>b"@[x]` is not: `[x]` is no
    RFC 5321 address literal), `parameters` not an object of
    string-or-null values, `rcptTo` not an array - is
    `invalidProperties` naming `envelope`. No other envelope address
    syntax is enforced.
  - Addresses are parsed by the one RFC 5321 `Mailbox` grammar
    (`src/addr_spec.rs`, shared with the SMTP listener and the fixture
    loader) and judged by the one identity rule
    (`src/sending_identity.rs`, shared with the `[[send_as]]` loader):
    they compare as mailboxes, the domain ASCII case-insensitively, the
    local part exactly once a quoted-string is unquoted, so an identity
    `alias@x` covers a From `"alias"@x` (RFC 5322 §3.4.1). A string
    that is not a mailbox covers and is covered by nothing. An
    identity address with the BARE local part `*` is a wildcard
    `*@domain` (RFC 8621 §6) permitting any address at that domain; a
    quoted `"*"@domain` is the literal mailbox named `*`.
  - The grammar is RFC 5321's, address literals checked strictly
    (IPv4, RFC 5321 IPv6, tagged), not RFC 5322's looser header
    `domain-literal`: a From `a@[x]` is no mailbox, so no identity
    covers it and the submission is `forbiddenFrom`, even when the
    client's own address parser accepts it.
  - The From is read from the raw header with `mail-parser`, which
    keeps a quoted local part as written. Known limit of mail-parser
    1.0.6: in the angle-addr form `Name <"a>b"@x>` it ends the address
    at the first `>` inside the quotes, so such a From comes back broken
    and is refused `forbiddenFrom`; the bare `"a>b"@x` form is read
    whole. `tests/submission.rs` pins both so a fixed parser shows up.

## Submissions

`EmailSubmission/get` and `EmailSubmission/set` (RFC 8621 §7), served
by `src/jmap_submission.rs`. To reschedule, Bifrost reads the submission
by id and requires a pending row with an `emailId`, a non-empty
`identityId`, and an envelope with recipients. It cancels with
`undoStatus: canceled` guarded by the read's `state`. A `stateMismatch` can trigger a fresh preflight.
A preflight that sees a canceled submission stops.

After cancellation, Bifrost queries for another pending or final
submission of the email. It guards the replacement create with the
cancel's `newState` or a freshly read submission state. The replacement
uses the same email, identity and recipients. Its MAIL FROM parameters
retain the other delivery options and replace the old hold with the
new `holduntil`.

Before replacing a draft, the client also calls `EmailSubmission/query`
with `limit: 1` and a filter matching the draft's `emailIds` and either
`pending` or `final` `undoStatus`. The query walks the account's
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

Mock contract:

- Every created submission is a row of its account, kept in the fixture
  image (so `POST /test/fixture/reset` empties it). Ids are
  `submission-<n>`, minted per account and never reissued within a
  fixture lifetime; one email can be submitted more than once.
- The EmailSubmission state is its own per-account token
  (`<seed>.sub<n>`), moved by exactly the `/set` calls that change a row.
  It is the `state` of `/get` and the `oldState` / `newState` of `/set`;
  a stale `ifInState` is a method-level `stateMismatch` that changes
  nothing. The implicit `Email/set` carries the Email state pair.
- A row holds `id`, `identityId` (always present: the create requires
  it), `emailId`, `threadId`, `envelope` (with every parameter as
  given), `sendAt` and `undoStatus`. `deliveryStatus` is `null` and
  `dsnBlobIds` / `mdnBlobIds` are empty: no delivery is simulated.
- An omitted or `null` envelope is derived from the assembled header
  block (RFC 8621 §7). MAIL FROM: the first address of the LAST Sender
  field when there is one, else of the last From field, kept as spelled
  when the identity permits it, else the identity's email. A wildcard
  identity's email is a pattern, not a mailbox, so there the fallback is
  the first address of the last From field, else the first From mailbox
  (all covered, the From check having passed). More than one such field
  or address is accepted, not refused (the RFC's SHOULD; Stalwart does
  not refuse either). A present field with no address gives no
  candidate. A derived MAIL FROM is never refused. RCPT TO is every To,
  Cc and Bcc mailbox in header order, deduplicated by mailbox (domain
  case-insensitively, unquoted local part exactly, so `Sales@x` and
  `sales@x` both stay; a string that is no mailbox by exact spelling),
  first spelling kept. A derived recipient must pass the explicit
  envelope's address rule (single line, `<` or `>` only inside a
  mailbox), so a stored envelope can always be replayed as an explicit
  one (the client's reschedule does): one that fails it refuses the create
  with `invalidRecipients`, the SetError's `invalidRecipients` array
  listing every failing address (RFC 8621 §7.5). An envelope with no
  recipients is `noRecipients`. Stalwart derives MAIL FROM from the
  identity alone; the mock follows the RFC.
- FUTURERELEASE (RFC 4865) on MAIL FROM, keyword case-insensitive:
  `holduntil` must be an RFC 3339 instant, `holdfor` whole seconds no
  larger than the advertised `maxDelayedSend`, never both, and neither
  given twice under two spellings; anything else is
  `invalidProperties` naming `envelope`. A hold (or a non-zero
  `holdfor`) makes the submission `pending`, else it is `final`. There
  is no clock: a pending row stays pending until canceled or destroyed,
  even past its release time. `sendAt` is the `holduntil` instant (at
  the precision given), else the email's `receivedAt` plus any
  `holdfor`.
- `update` may patch only `undoStatus`, and only to the string
  `canceled` (a `null` or other value is `invalidProperties`):
  `pending` becomes `canceled`, `canceled` is an unchanged success,
  `final` is `cannotUnsend`. Any other property is `invalidProperties`
  naming it; an unknown id is `notFound`. `destroy` removes a row (an
  unknown id is `notFound`) and touches no email.
- Every create, update and destroy is judged against the fixture as it
  stood when the call began; the `onSuccessUpdateEmail` /
  `onSuccessDestroyEmail` implicit `Email/set` then runs once, keyed by
  `#<creationId>` for a create or the submission id for an update or
  destroy. So an `onSuccessDestroyEmail` on one create cannot remove the
  email another create of the same call still has to validate. The
  implicit `Email/set` acts only on the request account's JMAP-visible
  emails and gives each email ONE outcome: a destroy wins over patches;
  otherwise every patch aimed at it applies in key order, all or none
  (`notUpdated` with the first refusal). A target gone missing is
  `notFound` in `notUpdated` / `notDestroyed`. RFC 8621 §7.5 fires those
  actions when the submission operation succeeds, so a held send is
  filed in Sent at create time, and a cancel does not undo that.
- The `created` entry is `{ id, threadId, sendAt, undoStatus }`.
- `EmailSubmission/changes` and `/query` stay `unknownMethod`; no flow
  issues them.

## Methods the client can issue that the mock does not serve

Each answers `unknownMethod`, which the client treats as a capability
change. None is reached by open, inventory, delta, the
flag / move / delete mutations, draft save, or a plain immediate send.
Where the client gates a method on a capability the session does not
advertise (vacation, quota), it refuses locally as unsupported and the
method never reaches the wire against this mock.

| Method | Reached by |
|---|---|
| `VacationResponse/get`, `/set` | settings; gated on `urn:ietf:params:jmap:vacationresponse`, not advertised |
| `Quota/get` | settings; gated on `urn:ietf:params:jmap:quota`, not advertised |
| `SieveScript/query`, `/get`, `/set`, `/validate` | server-side filters |
| `Thread/changes` | served, but no current sync path calls it |
| `Email/copy`, `Email/parse`, `SearchSnippet/get`, `Blob/copy`, `Blob/get`, `Blob/lookup`, `Principal/getAvailability`, `CalendarEvent/parse`, `ContactCard/parse`, `Core/echo`, every `*/queryChanges` but Mailbox's and Email's, `AddressBook/set`, `Calendar/set`, `ShareNotification/*` | no sync path |

The WebSocket upgrade sends `Sec-WebSocket-Protocol: jmap`
and the client rejects a response without it, so the mock's
`ws.protocols(["jmap"])` echo is what the handshake needs.

## State tokens

The initial-sync code persists state tokens at the end:

- `get_mailbox_state` reads `state` off a bare `Mailbox/get` response.
- `get_email_state` reads `state` off an empty `Email/get` response
  (ids = `[]`).

Both must be present and non-empty strings. Any stable value is
fine - `"v0"`, `"fixture-state"`, the SHA of the fixture file -
the mock just has to return the same string consistently within a
process lifetime.

## `Mailbox/changes` and `Email/changes`

Wired against the real per-state change log
(`Fixture::change_log`). The seed state is set at fixture-load
time; each successful `Email/set` / `Mailbox/set` envelope appends
a transition and bumps `Fixture::state` to `<seed>.<n>` (counter
monotonic). Semantics:

- `sinceState == fixture.state` -> empty delta. `newState` echoes
  back, `hasMoreChanges = false`, `created/updated/destroyed = []`.
  `Mailbox/changes` always carries `updatedProperties` (RFC 8621
  §2.2, below); `Email/changes` is the plain RFC 8620 §5.2 method
  (RFC 8621 §4.3) and carries none.
- `sinceState` matches any retained transition's `from_state`, or
  the seed while the ring has evicted nothing -> walk forward and net
  each touched id by whether the record existed at the window's two
  ends (`Transition::presence`, derived by the change log, not by the
  writer): both = updated, end only = created, start only =
  destroyed, neither = omitted. That is the RFC 8620 §5.2 result
  (created+destroyed cancels, created+updated is created, updated+
  destroyed is destroyed) and also covers a REISSUED id, which the
  order-blind list union got wrong: destroyed and re-created under the
  same id (a change script, a CalDAV PUT after DELETE, or both inside
  one step) is an update, because the client's copy is stale, not
  gone. Lists keep first-touch order so the byte-stable invariant
  holds. `Email/changes` reaches the same
  result through each email's JMAP visibility at both ends of the
  window, which also turns a message hidden or revealed by IMAP
  `\Deleted` into a destroy or a create (see "IMAP `\Deleted` is
  invisible to JMAP").
- A change that only moves a mailbox's counts is a Mailbox update.
  Mailbox counts are Mailbox properties (RFC 8621 §2.1), so a keyword
  or `\Deleted` toggled on a member, a move, a thread join or a Trash
  role change all report every mailbox whose four counts moved. The
  change log derives this instead of trusting producers: it keeps the
  counts each mailbox last served (`Observed::counts`) and, after
  every transition that touches mail, recomputes them for the touched
  accounts with the same function `Mailbox/get` serves
  (`Fixture::jmap_mailbox_counts`), recording the movers in
  `Transition::mailbox_counts_moved`. A mailbox that moved no count is
  not reported (a `$flagged` toggle reports nothing).
- `updatedProperties` is the four count names (`totalEmails`,
  `unreadEmails`, `totalThreads`, `unreadThreads`) when every surviving
  update in the window came only from a count move, and `null`
  otherwise: a window that also renamed, re-parented or re-roled any
  of those mailboxes, destroyed and re-created one under the same id,
  or that has no updates at all.
- `sinceState` is unknown (older than seed, or evicted from the
  bounded ring at `ChangeLog::MAX_TRANSITIONS`, the seed included
  once anything has been evicted, since a walk from it would omit the
  dropped changes) -> `cannotCalculateChanges`. The client falls back to a fresh
  `Email/query` + `Email/get` round.
- `maxChanges` pages the walk (below).

## `/changes` paging (`maxChanges`)

Every JMAP `/changes` method (Email, Thread, Mailbox, Calendar,
CalendarEvent, ContactCard, Identity) is one handler over
`Fixture::jmap_changes` (`src/fixture/jmap_changes.rs`), so the rule
below holds for all seven.

- `maxChanges` absent or `null`: no cap, one page to the current
  state. Zero, negative or non-integer: `invalidArguments`.
- Capped: the page is the LONGEST prefix of the window, ending at a
  retained transition's `to_state`, whose net `created` + `updated` +
  `destroyed` fits the cap and which reports no id destroyed that is
  present at any later boundary of the window. `newState` is that
  `to_state` (a valid `sinceState` for the next call) and
  `hasMoreChanges` is `true` when the page stops short of the current
  state. The second condition is RFC 8620 §5.2's ban on reporting a
  record created after a response deemed it destroyed: without it a
  reissued id pages as destroyed, then created. Checking only the net
  delta of the rest of the window is not enough; a later page can
  expose a transient reappearance the rest nets away.
- Longest, not first: net counts are not monotonic (create then
  destroy nets to nothing), so an oversized first transition does not
  by itself refuse the call.
- No boundary satisfies both -> `cannotCalculateChanges` (§5.2 requires
  it when no intermediate state can be calculated).
- Safety is judged against the log as it stands when the page is
  served. A reissue landing between two pages can still read as
  destroyed then created - exactly as it does across two unpaged polls.
- `Mailbox/changes` `updatedProperties` is computed over the page's
  transitions only.
- `Thread/changes` at an intermediate boundary takes each member's
  visibility at that boundary from the change log (its first later
  record's `before`), not from the live fixture.
- `*/queryChanges` is a separate contract (`tooManyChanges`) and does
  not page; `Mailbox/queryChanges` and `Email/queryChanges` are always
  `cannotCalculateChanges`.

`Email/set`, `Mailbox/set`, `CalendarEvent/set`, and `ContactCard/set`
accept an omitted or null `destroy` or an array of string ids. Other
values, including arrays with non-string members, produce a method-level
`invalidArguments` before any create, update, or destroy in the call
is applied.

## Advertised limits

The core capability uses the constants in `src/jmap_limits.rs` for
the HTTP and method limits.

- More than `maxCallsInRequest` method calls: request-level HTTP 400,
  `application/problem+json`, `type`
  `urn:ietf:params:jmap:error:limit`, `limit: "maxCallsInRequest"`
  (RFC 8620 §3.6.1). No call runs and none is logged. Implicit
  responses (`EmailSubmission/set`'s `Email/set`) are not calls.
- A `/get` with an explicit `ids` array longer than `maxObjectsInGet`:
  `requestTooLarge` before the handler runs. With `ids` null or absent,
  `requestTooLarge` when the full result would exceed it (§5.1); never
  a truncated list.
- A `/set` (Email, Mailbox, CalendarEvent, ContactCard, Identity,
  EmailSubmission) whose `create` + `update` + `destroy` entries
  together exceed `maxObjectsInSet`: `requestTooLarge`, nothing
  applied. `EmailSubmission/set` counts its own maps, not the implicit
  `Email/set` its `onSuccess*` arguments cause. `Email/import` is not
  capped: it is not a `/set`, and RFC 8621 §4.8 lists no
  `requestTooLarge`.
- The argument checks (explicit ids, `/set` counts, `maxChanges`) run
  before a Lua `on("jmap", ...)` override, so a script cannot mask
  them; the `ids: null` check needs the handler's result, so a
  scripted override, which replaces the response whole, wins over it.
- `POST /jmap/api` accepts bodies through `maxSizeRequest`
  (10,000,000 bytes). A JSON request above the cap receives HTTP 400
  with an `application/problem+json` JMAP limit problem naming
  `maxSizeRequest`. The upload endpoint accepts bodies through
  `maxSizeUpload` (50,000,000 bytes) and returns HTTP 413 above it.
- The API and upload endpoints each admit four concurrent requests
  across all accounts, using independent pools. A slot covers body
  extraction and handler execution. An excess request receives HTTP
  429 with an `application/problem+json` JMAP limit problem naming
  `maxConcurrentRequests` or `maxConcurrentUpload`.

A fixture with no recorded mutations (the post-load steady state)
hits the first branch: any `sinceState == seed` returns empty.
That preserves the v0 "no change history" behaviour for read-only
fixtures while letting tests that mutate prove the round-trip
through delta.

## `Email/set` and `Mailbox/set`

RFC 8621 §4.6 (`Email/set`) and §2.5 (`Mailbox/set`). v0 accepts
the canonical create / update / destroy maps; mutations apply
in-place to the fixture, bump `state`, and record a transition
visible to the next `Email/changes` / `Mailbox/changes`.

`ifInState`, when present, is checked against the current state
before any mutation; mismatch returns `stateMismatch`.

### `Email/set` create

Every property a create names is either stored or refused; none is
dropped (RFC 8620 §5.3). Accepted: `mailboxIds`, `keywords`,
`receivedAt` (a `UTCDate`; omitted, the deterministic anchor - the
latest `receivedAt` in the fixture, or a fixed epoch), `sentAt` (a
`Date`, the `Date` header; omitted, `receivedAt`), `messageId` /
`inReplyTo` / `references` (bare ids, stored bracketed; a create that
gives no `messageId`, or an empty one, gets
`<emailId@saehrimnir.invalid>`, unique among generated ids since email
ids are never reissued), `from`, `to`, `cc`, `bcc`,
`replyTo`, `sender`, `subject`, the body properties and
`header:*` properties.

The body comes either as `bodyStructure` (what the client
sends: a text/plain and / or text/html leaf, under
`multipart/alternative` plain-first when both, inside `multipart/mixed`
with one `blobId` leaf per attachment) or as the flat `textBody` /
`htmlBody` / `attachments` lists; giving both is `invalidProperties`
naming the flat one. Each leaf carries exactly one of `partId` (a
`bodyValues` entry, which must exist) and `blobId`; `type`, `name`,
`disposition` and `cid` must be single-line strings. The structured
replacement forms for carried MIME headers are described below. Other
leaf properties such as `language` and `location` are refused. A multipart node (one with
`subParts`) carries only `type`, with no parameter, and `subParts`.

The Email stores a plain-text and an HTML representation (either or
both) and every protocol renders them through one MIME tree, so a body
is stored whole or refused, never flattened. `bodyStructure` must be a
body core, either one text/plain or text/html leaf or a
`multipart/alternative` with plain text followed by HTML. A
`multipart/mixed` starts with that core and then holds its `blobId`
attachments. For an attachment-only mixed, the first leaf is identified
by attachment metadata, a non-body media type, or an untyped blob.
A text/html leaf after the body stays an attachment. Other shapes and
unrepresentable body metadata are `invalidProperties` naming
`bodyStructure`. The flat lists
keep their roles: at most one `textBody` part (`partId`, text/plain),
at most one `htmlBody` part (`partId`, text/html), and `attachments`
parts are `blobId`s; anything else is `invalidProperties` naming the
list. A body leaf stores either its `bodyValues` value or the value from
a same-type, structured body blob on a JMAP-visible email in the request
account. The body type can be given by `type` or `header:Content-Type`.
UTF-8 is the only supported charset. A carried attachment with raw
`Content-Type`, `Content-Disposition`, and optional `Content-ID`
must match an existing attachment's headers and blob.
Every `blobId` attachment leaf
becomes an attachment (`hasAttachment` true), its bytes resolved from
this account's `Blob/upload` store, else from an attachment of one of
its JMAP-visible emails; a `cid` with no disposition is inline. An id
naming both an upload and a stored attachment with different bytes is
`invalidProperties` (the download route would serve the stored one).
Every unresolvable id, including one uploaded to another account, is
named in one `blobNotFound` (`notFound`) and nothing is created. There
is no `Blob/copy`, so a cross-account attachment handle cannot be
reused. `Blob/upload` to an undeclared account is a 404 problem.

Any other property, a server-set one (`id`,
`blobId`, `threadId`, `size`, `preview`, `hasAttachment`) and
`headers` are `invalidProperties` naming them. A subject, address or
message id containing a line break is refused, so no value can start
a header field of its own.

`header:{name}[:as{Form}][:all]` (the client writes
`header:Disposition-Notification-To:asAddresses` on a read-receipt
send):

- The value is encoded back to header text by its form - `asRaw`
  verbatim (its leading whitespace and folds kept; a CR or LF other
  than a CRLF fold is refused), `asText` (RFC 2047 when not ASCII),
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

`sender` has no slot of its own: it is stored as a `Sender` field, and
`Email/get` reads `sender` back from the header block for every email.

`Email/set` patch shapes ratatoskr drives:

- `keywords` (full replace, `String[Boolean]`) and
  `keywords/<flag>` (`true` to add, `null` or `false` to remove).
- `mailboxIds` (full replace, `String[true]`) and
  `mailboxIds/<id>` (`true` to add, `null` or `false` to remove).
- Anything else is refused per item, with the RFC 8620 §5.3 split
  below.

### `invalidPatch` vs `invalidProperties`

Every JMAP `/set` update (Email, Mailbox, ContactCard, CalendarEvent)
first runs its PatchObject through `jmap::parse_patch`. Keys are RFC
6901 pointers: `~1` decodes to `/` and `~0` to `~`, so a client's
`keywords/work~1urgent` sets the keyword `work/urgent`.

`invalidPatch` (no `properties` member; the RFC defines none for it) -
the PatchObject itself is malformed:

- the patch is not a JSON object;
- a key has an empty reference token (`keywords/`, `a//b`) or a `~`
  not followed by `0` / `1`;
- one key is a prefix of another (`keywords` with `keywords/$seen`);
- a pointer's parent does not exist or is not a container: below an
  unknown property (`bogus/x`), below a keyword / mailbox boolean
  (`keywords/$seen/x`), below a scalar Mailbox property (`name/x`).

`invalidProperties` (with `properties`) - the patch is well-formed but
the record it would produce is not: an unknown property (`bogus`), an
immutable one (`subject`, or a pointer below it like `from/0`, since
RFC 8621 §4 lets only `keywords` and `mailboxIds` change), a
server-set Mailbox counter (`totalEmails`), or a wrongly-typed value
(`keywords/$seen: "yes"`).

The client maps both types to the same request-malformed classification
and keeps the wire code as evidence, so the split changes no consumer
behaviour; it exists so the mock answers what a conforming server
answers.

`Mailbox/set` additionally accepts `shareWith` (RFC 9670 adds it to
Mailbox as a client-mutable `Id[MailboxRights]|null`) whole or as
`shareWith/<id>` / `shareWith/<id>/<right>` pointers. The client can emit all three forms. The mock models no share list,
so the value is type-checked and not stored.

`CalendarEvent/set` keeps accepting unknown top-level keys (JSCalendar
is extensible); `ContactCard/set` refuses a property the contact model
cannot store with `invalidProperties` (store or refuse, see the
contacts section). Both share the structural `invalidPatch` checks.

`keywords` and `mailboxIds` are both RFC 8620 `Set`s, so a member's value MUST be
`true`: on the full-replace form a key mapped to `false` is NOT a
member and is dropped, exactly as if it had been omitted. That keeps
the two forms agreeing on what `false` means. `null` is a removal only
on the per-member patch form (`mailboxIds/<id>: null`); in a whole map,
as in any other value that is not a boolean (a string, a number), it is
`invalidProperties`, in create bodies as well as patches, rather than a
silently dropped key.

### `mailboxIds` can never end up empty

RFC 8621 §4.1.1: an Email "MUST belong to one or more Mailboxes at all
times". JMAP has no All Mail, so a mutation whose result is an empty
`mailboxIds` has no representable outcome, and the mock refuses it
with a per-item `SetError`:

```json
"notUpdated": { "email-001": {
  "type": "invalidProperties",
  "description": "mailboxIds must name at least one mailbox: ...",
  "properties": ["mailboxIds"]
}}
```

Every `invalidProperties` SetError the mock emits across the JMAP
`/set` surfaces carries the RFC 8620 §5.3 `properties` array naming
the offending property (for a wrongly-typed per-member value, the patch
path itself, e.g. `keywords/$seen`). The key is omitted, not `[]`, when
the whole object rather than one field is at fault (a create body that
is not a JSON object; a patch that is not one is `invalidPatch`).

The same refusal reaches `EmailSubmission/set`'s
`onSuccessUpdateEmail`. Per RFC 8621 §7.5 that argument is an implicit
`Email/set`, and the mock returns its response directly after the
`EmailSubmission/set` response under the same callId whenever
`onSuccessUpdateEmail` or `onSuccessDestroyEmail` is non-null.
Omission and `null` are accepted for both. A non-null
`onSuccessUpdateEmail` must be an object, and a non-null
`onSuccessDestroyEmail` must be an array containing only strings.
An invalid argument shape returns method-level `invalidArguments`
before any mutation. A non-object patch inside a valid update map
is reported as `invalidPatch` for the affected email. A rejected
patch leaves the submission in `created` (it did succeed) and
puts the email id in the implicit `Email/set`'s `notUpdated`; a
destroyed email shows in its `destroyed`. The mock also logs the
rejection, and any `onSuccess*` key naming no create in the call, to
stderr.

This covers every shape that reaches the empty set:

- full replace with `{}` or with an all-`false` map;
- `mailboxIds/<id>` set to `null` or `false` where `<id>` is the last
  remaining membership;
- `Email/set` create and `Email/import` with an empty / all-`false`
  `mailboxIds` (RFC 8621 §4.6 requires the new Email to name a
  Mailbox); those land in `notCreated`.

The check runs once after the whole patch is folded in, so it is
order-insensitive: a patch that drops one mailbox and adds another
nets out non-empty and applies. A refusal is per item and total - no
partial mutation, no state bump, no transition appended, so the next
`Email/changes` shows nothing for that id and any sibling update in
the same envelope still applies.

Contrast with the other protocols, which genuinely disagree here:

- **Gmail** treats "no container" as a real state (All Mail), so
  `batchModify`/`modify` removing the last container is an ARCHIVE and
  the message lands in the `role = "archive"` mailbox. See
  `reference/ratatoskr-gmail-surface.md`.
- **IMAP** destroys it: `EXPUNGE` on the last mailbox membership
  removes the message outright.
- **Graph** never reaches the case; a move always writes exactly one
  non-empty parent folder.

A well-behaved client never produces the empty shape anyway (the client's
bulk move REPLACES membership with the destination). The rejection
exists so a buggy or hostile mutation gets the answer a conforming
server gives, instead of the mock manufacturing an unmailboxed email
that downstream sync would then ingest.

`Mailbox/set` honours `name`, `parentId`, `sortOrder`, `role`,
`isSubscribed` on both create and update. Destroy fails with
`mailboxHasEmail` while any email still references the mailbox
in its `mailboxIds` - including one hidden from JMAP by IMAP `\Deleted`,
since the destroy drops the mailbox without touching its members and
letting it through would leave that email naming a gone mailbox (an
accepted side channel: such a mailbox reports `totalEmails: 0` yet
refuses until IMAP expunges) - and with `mailboxHasChild` (RFC 8621 §2.5) while
any mailbox that survives the call still names it as `parentId`. A
child destroyed in the SAME call stops blocking its parent, but only
once it is actually gone: destroys run in waves, so a child refused
for its emails keeps its parent alive rather than leaving a dangling
`parentId`. `destroyed` lists ids in the order they went (children
first).

A `parentId` (create or update) must name a mailbox of the request's
account other than the mailbox itself. Whether the new parents close a
CYCLE is judged on the forest the whole call leaves behind, not record
by record: RFC 8620 §5.3 allows a transiently invalid intermediate
state, so a swap (A leaves B while B moves under A) applies, while the
parent changes that would really sit on a cycle are refused
(`invalidProperties`, `parentId`).

The remaining creates, updates and destroys also have to leave a
valid shared mailbox tree, including unique sibling names, roles
and protocol paths. A valid final tree can reuse a name freed by
another operation in the same call. If the proposed final tree
conflicts, the server restores the pre-call mailbox image and
creation-id map, then applies operations in order with per-object
`invalidProperties` refusals. Each operation in this replay has
to be valid against the tree reached so far. See RFC 8620 section 5.3.

Server-assigned ids are deterministic for byte-stable transcripts:
created emails come back as `mock-email-<n>`, mailboxes as
`mock-mailbox-<n>`, events as `mock-event-<n>`, contacts as
`mock-contact-<n>` (and Graph categories as `mock-category-<n>`).
Counter values reset across fixture loads (and on
`POST /test/fixture/reset`). Within a run a minted id is never issued
again, even after its record is destroyed: a reissued id would alias a
client's stale references (a `createdIds` map, a cached record). Each
counter also learns every id of its own shape any path creates (a
change script authoring one), and skips an id that is live. A change
script that authors a destroyed id again on purpose is fault
injection, and so is a CalDAV / CardDAV client PUTting a deleted href
again (ordinary client traffic there); the mint paths never do it, and
the change log reports such a reissue correctly - an update, not a
cancelled create and destroy.

### Account scoping

RFC 8620 §5.3 scopes every id in a `/set` call to the request's
`accountId`. Across `Email/set`, `Mailbox/set`, `CalendarEvent/set`,
`ContactCard/set` and `Email/import`:

- a record in another account is `notFound` to update and destroy,
  exactly as it is to `/get` (and an update that fails is reported
  under the resolved server id, never under a `#creationId`);
- a container a record is placed in - an email's `mailboxIds` member,
  a mailbox's `parentId`, an event's `calendarIds`, a card's
  `addressBookIds` - must exist AND belong to the request's account,
  on create and on update alike; a missing or foreign one is
  `invalidProperties` naming the property. An email whose
  `mailboxIds` straddle two accounts is refused, and a created record
  lives in the request's account (never in whichever account its first
  container happened to belong to);
- for an email patch the check runs on the folded result, so removing
  a membership (`mailboxIds/<id>: null`) never needs `<id>` to exist;
- an event and a card live in exactly one container in the fixture, so
  a whole `calendarIds` or `addressBookIds` map must have exactly one
  key with value `true`. A member-path update is applied to the current
  set. A move sends `calendarIds/<old>: null` and
  `calendarIds/<new>: true`, or the corresponding `addressBookIds`
  paths. These two properties also accept `false` as a compatibility
  spelling for removal by path. A patch must leave exactly one
  container or it returns `invalidProperties`. A move is an update in
  the account-wide JMAP changes. Graph's source `calendarView/delta`
  emits a tombstone for each row that leaves the tracked window, and
  the destination delta emits the rows that enter its window. Graph's
  `contactFolders/{id}/contacts/delta` uses the contact's recorded
  placement to emit a tombstone in the source and a contact row in the
  destination.

`EmailSubmission/set` scopes only what it models: the `emailId` it
submits must be a JMAP-visible email of the request's account
(`notCreated` otherwise), the required `identityId` must be one of that
account's identities whose address covers the message From and any
explicit envelope MAIL FROM (see "Identities"), and the implicit
`Email/set` acts on that email. Its `update` and `destroy` maps resolve
submission ids among the request account's own rows (see
"Submissions"); another account's submission is `notFound`.

The rule is one function per container kind (`jmap_scope::SetScope`),
shared by every create and update path. The test-admin change script's
`email_update` / `mailbox_update` ops run through the same patch
appliers scoped to the record's own account, and `email_move` /
`mailbox_destroy` apply the same account and `mailboxHasChild` rules.

### Creation references

RFC 8620 §3.3 / §5.3: any Id position in a `/set` call may carry
`#<creationId>`, naming the record a create earlier in the same API
request produced. The mock keeps ONE request-wide, untyped map, seeded
from the request's `createdIds` and grown by every successful create
of every method (`Email/set`, `Mailbox/set`, `CalendarEvent/set`,
`ContactCard/set`, the `Email/import` `emails` keys, and
`EmailSubmission/set`). A reused creation id maps to the most recent
SUCCESSFUL create. References resolve in update keys and destroy
entries (an unknown one is `notFound`), and in `mailboxIds` keys and
`mailboxIds/#x` paths, `parentId`, `calendarIds`, `addressBookIds` and
a plain `EmailSubmission` `emailId` (an unknown one is
`invalidProperties`). Mailbox creates within one call run in
dependency order, so a child may name a parent that sorts after it;
creates that wait on each other are refused as a cycle.

The response carries `createdIds` iff the request did, holding the seed
plus every creation. This is distinct from the RFC 8620 §3.7 result
reference (`"#emailId": { resultOf, name, path }`) the client's send path
uses, which keeps resolving against earlier responses as before.
The client's send requests carry an EMPTY `createdIds` object, asking
the server to return the map, and read the response's entry for the
submission creation id (`submit0`) as evidence of what was created
when the per-method answer is missing or disagrees; its creation
reference is the `#<submissionCreateId>` key of `onSuccessUpdateEmail`
/ `onSuccessDestroyEmail`.

## `Thread/get`

RFC 8621 §3. Not part of the initial sync, but the client probes it
when it opens an account; if the method returns `unknownMethod` the
open fails and no sync runs at all. The legacy client's open path
never needed it.

What the mock serves:

- Request: `{ accountId, ids }`. `ids = null` (or omitted) lists
  every thread in the account; an explicit id array returns matched
  threads, unknown ids land in `notFound`.
- Per Thread object: `{ id, emailIds }`. The mock has no separate
  thread resource - threads are derived from each email's
  `thread_id` (which defaults to the email's own id when the fixture
  doesn't set one, so an un-threaded fixture is all single-message
  threads). Server-created replies in the paths listed under "Threading"
  in `reference/fixture-format.md` can join their parent's thread
  (`Fixture::reply_thread`, the v0 form of the RFC 8621 §3 suggestion):
  its `inReplyTo` ids, then its `references` last to first, are looked
  up as Message-IDs in the same account, and the first match whose
  subject equals the new one after stripping leading `[list]` tags and
  `Re:` / `Fwd:` / `Fw:` / `Aw:` / `Sv:` / `Vs:` prefixes (whitespace
  and case ignored) gives its `thread_id`. No match, or a deliberately
  changed subject, leaves the message its own thread. Authored fixture
  mail is never re-threaded. `emailIds` is sorted by `receivedAt` ascending (RFC 8621
  §3) with `id` lexicographic as a deterministic tiebreak.
- Reads scope to the request's `accountId` via `jmap_emails_for`, so a
  multi-account fixture's secondary threads don't leak and a message
  hidden by IMAP `\Deleted` is not a member.
- `state` reuses the fixture-level state token, like the other
  `/get` responses.

`Thread/changes` (RFC 8621 §3.2) is served. Mail sync uses
`Email/changes` and `Mailbox/changes`, rejects Thread cursors, and
builds thread inventory from Email inventory. The mock projects
thread changes from the same
per-email JMAP visibility record `Email/changes` walks (below): a
thread whose visible membership appeared in the window is `created`,
one that emptied (its last visible email destroyed or hidden) is
`destroyed`, and one that kept a visible member while that membership
changed is `updated`. A member's keyword change leaves the Thread -
which is only its `emailIds` - unreported. The record keeps each
email's `thread_id`, so a destroyed email still tombstones its thread.
Unknown / evicted `sinceState` -> `cannotCalculateChanges`.

## IMAP `\Deleted` is invisible to JMAP

RFC 8621 §4.1.1: JMAP has no `\Deleted` keyword, and a message carrying
it MUST NOT be visible over JMAP, counts included. The fixture spells
IMAP `\Deleted` as the keyword `$deleted` (compared case-insensitively),
and every JMAP read and id lookup goes through
`Fixture::jmap_emails_for`, which drops such a message:

- `Email/get` reports it `notFound`; `Email/query`, `Thread/get` and
  `Mailbox/get` counts (`totalEmails`, `unreadEmails`, the thread
  counts) leave it out; the `/jmap/download/{accountId}/...` blobs of
  it 404 (that route now resolves within its path `accountId`).
- `Email/set` update / destroy of it is `notFound`; `EmailSubmission/set`
  naming it is `invalidProperties` on `emailId`, as for any missing
  email.
- `Email/changes` reports by visibility at both ends of the window, not
  by what the log recorded: `record_transition` stores, for every email
  a transition touches, whether JMAP could see it before and after
  (`JmapVisibility`, against the `Fixture::observed` ledger, which
  is part of the reset baseline). Per email, hidden -> visible is
  `created`, visible -> hidden `destroyed`, visible -> visible
  `updated`, hidden throughout nothing - which also yields RFC 8620
  §5.2 dominance. So an IMAP `STORE +FLAGS (\Deleted)` leaves JMAP as a
  destroy and its undo comes back as a create; an update to an unseen
  id is never reported (ratatoskr hydrates an unknown `updated` id with
  `Email/get`, and `notFound` there fails the hydration).
- A JMAP write may not SET the keyword: an `Email/set` create, an
  `Email/import`, an `Email/set` update and an `onSuccessUpdateEmail`
  patch that would add `$deleted` are `invalidProperties` naming
  `keywords`. Here it would not be a user keyword but IMAP `\Deleted`,
  hiding the message from its own writer. The change-script
  `email_update` op shares the patch code but is not a JMAP write, so
  it can still stage the flag.
- `Mailbox/set` destroy still counts a hidden member (see
  "`Email/set` and `Mailbox/set`").

Graph and Gmail never projected `$deleted` and are unaffected.

## Contacts (`AddressBook/*` + `ContactCard/*`)

RFC 9610 (JMAP for Contacts) over RFC 9553 (JSContact). A
`ContactCard` is a JSContact Card object plus a server-set
`addressBookIds` membership map; an `AddressBook` is the JMAP
projection of a contact folder. Handlers live in
`src/jmap_contacts.rs`.

The client discovers address books with `AddressBook/get`. Listing
and search page `ContactCard/query` with `calculateTotal` and load
the returned ids with `ContactCard/get`. A search scoped to a book
combines `text` and `inAddressBook` with AND. The client writes with
`ContactCard/set`. Listing and search use the query and get methods
above, independently of `ContactCard/changes`.

Contacts are optional at account open. The primary contacts route
comes from the session's primary contact account, while shared
contact routes come from the accounts that advertise contacts.
The mock advertises `urn:ietf:params:jmap:contacts` when the fixture
carries any `[[contact_folder]]`, with `maxAddressBooksPerCard: 1`
and `mayCreateAddressBook: false`.

What the client reads off an AddressBook:
`id`, `name` (defaults to "Address Book"), `isDefault`, and
`myRights`. The client derives its card create, update and delete
capability flags from `mayWrite`. The projection grants `mayRead` and
`mayWrite`, reports `mayShare` and `mayDelete` as false, and serves
`shareWith: null`.

What the client reads off a card:

- `id` - the JMAP record id (string).
- `addressBookIds` - the client exposes the lexicographically smallest
  member id as the card's address book.
- `name.full` - display name (falls back to `name.given`).
- `emails` - `address`, kind from `label` then the first `contexts`
  key, primary from the lowest `pref` rank.
- `phones` - `number`, kind from `label`, then `features`, then
  `contexts`; `pref` as for emails.
- `organizations` (`name`, REQUIRED as a string or the entry is
  skipped) joined to `titles` by `organizationId`.
- `addresses` - `components` (street kinds joined as lines, plus
  `locality` / `region` / `postcode` / `country`), `full` as the
  formatted text, kind from the first true `contexts` key, and `pref`.
  The client reads custom postal kinds but refuses an address write
  that includes a kind outside `private`, `work`, `billing` and
  `delivery` before sending a request.
- `notes` (`note`), `media` (`kind == "photo"` -> `uri`).

What the mock serves:

- `AddressBook/get` - one AddressBook per fixture `ContactFolder`
  (`id`, `name`, `isDefault`, `sortOrder: 0`, `isSubscribed: true`,
  `myRights` as above). `ids = null` lists; an id array partitions.
- `ContactCard/get` - a Card per fixture `Contact` with `@type`
  `"Card"`, `version` `"1.0"`, `id` + `uid` (both the contact id),
  `addressBookIds: { <folder_id>: true }`, `kind: "individual"`, and
  each stored field below; an empty field emits no map.

Card projection (one codec, `src/jmap_contacts.rs`, read and write):

| Model | JSContact |
|---|---|
| `display_name` | `name: { @type: Name, full }` |
| `emails[i]` | `emails.e<i+1>: { @type: EmailAddress, address, <label>, pref? }` |
| `phones[i]` | `phones.p<i+1>: { @type: Phone, number, <label>, pref? }` |
| `organizations[i]` | `organizations.o<NNNN>: { @type: Organization, name }` (`""` for a title-only org) + `titles.t<NNNN>: { @type: Title, kind: title, name, organizationId: o<NNNN> }` when titled; NNNN is the 1-based index zero-padded to 4 |
| `addresses[i]` | `addresses.a<i+1>: { @type: Address, components, isOrdered: false, full?, <label>, pref? }`; components are one `name` per street line, then `locality`, `region`, `postcode`, `country` |
| `notes` | `notes.n1: { @type: Note, note }` |
| `photo` | `media.p1: { @type: Media, kind: photo, uri }` (`ContactPhoto::uri`, so inline bytes are a base64 `data:` URI) |

Label rule (`<label>` above): `home` is `contexts: { private: true }`,
`work` is `contexts: { work: true }`, an address's `billing` /
`delivery` their own contexts, and a phone's RFC 9553 feature kinds
(`mobile`, `voice`, `text`, `video`, `main-number`, `textphone`,
`fax`, `pager`) a `features` key. For custom labels, email and phone
entries use free-text `label`. RFC 9553 has no `Address.label`.
The mock puts a custom postal label in one `contexts` key. It preserves
the exact spelling, including case, commas and empty strings. Bare
unregistered keys such as `summer` are a mock extension to RFC 9553's
registered or vendor-defined context values.

On write, a `private` context stores `home`. Every other single
context, a phone feature key, and a legacy `label` input store their
strings verbatim. A stored literal `private` and stored `home` both
appear as the `private` context. Echoing that context in an explicit
address write stores `home`.
Preference: `pref: 1` marks the stored primary (at most one per list).

Write rule: store or refuse, never drop. `ContactCard/set` create and
update use the same property codec. An update reads only the top-level
properties the patch names. A supplied `null` removes that property.
Omitted card data stays in its stored form, including the address labels
and inline photo media type. Organizations and titles share one stored
list. If the patch names just one, the other comes from the stored read
projection and the two are interpreted together. An organizations-only
patch must retain any keys referenced by the stored titles.
Each of these is `invalidProperties` naming the property, with nothing
written: a `pref` other than 1 (the model keeps a flag, not a rank);
two `pref: 1` in one list (`Contact::check_preferences` on the final
contact); more than one `contexts` / `features` key, or two label
sources on one entry; an address component kind other than `name` /
`locality` / `region` / `postcode` / `country`, or a scalar component
given twice; an organization key other than `name` (so `units`); a
title of `kind` other than `title`, a title naming no organization, or
two titles on one organization; more than one note; a `media` entry of
any kind but `photo`, more than one photo, or a base64 `data:` URI
with invalid bytes or an invalid inline media type (see
[fixture photo rules](fixture-format.md)); a Card property with no slot
(`nicknames`, `onlineServices`, ...); a client-chosen `id` / `uid`, or
a `@type` / `version` / `kind` other than `Card` / `1.0` /
`individual`; and a pointer below a stored map (`emails/e1/pref`),
because map keys are derived from position and not kept. Map entries
are read in numeric key order (`e2` before `e10`), so a client's
unpadded `e0`..`e10` keys keep list order. A title with no
`organizationId` is a title-only organization; an empty organization
name reads back as none.

For writes to emails or the organizations and titles pair, hidden
parts are carried from the stored contact with `carry_hidden`: an
email's display name (Graph `emailAddress.name`) by address, an
organization's department by organization name. Empty and absent names
share the same identity for this match. A changed address or organization
identity is a removal plus an addition, so nothing carries to it. A
write matching duplicate stored identities with different hidden values
is ambiguous and returns `invalidProperties`.
`ContactCard/get` emits known `created` and `updated` instants as
UTCDateTime strings. Create and update accept either date as a
UTCDateTime string or null. Dates are independent. A missing creation
date on update preserves the stored value. A content edit with an
omitted or echoed `updated` clears the revision and reports
`{"updated": null}` for that card in the SetResponse. An address-book
move alone preserves the revision.

- `ContactCard/query` - `Email/query`-shaped envelope. Filter conditions
  are AND-ed. Supports `inAddressBook` (folder membership), `text`
  (case-insensitive substring within a displayed name, email address,
  phone number, organization name, title, postal address component or
  full address, note, or custom label, including postal labels carried
  in `contexts`),
  `createdBefore`, `createdAfter`, `updatedBefore` and `updatedAfter`.
  A date bound must be a UTCDate string or the method returns
  `invalidArguments`. Before is exclusive and After is inclusive.
  A missing date fails any bound on that property. This includes
  `updated` after a content edit clears the revision. Nested
  FilterOperators support AND, OR and NOT. An unknown condition
  returns `unsupportedFilter`.
  Supports `position`, `limit`, `calculateTotal`, and anchor continuation.
  Sort keys `created` and `updated` compare instants in the requested
  direction. Missing dates sort last in either direction. Ties fall
  through to the next key, then to ascending id, the default order.
  Collation is ignored for dates. Other sort properties return
  `unsupportedSort`, including `name/given`, `name/surname` and
  `name/surname2`. People name parts and CardDAV's retained `N`
  are protocol-specific. The anchor resolves against the filtered and
  sorted result set. A missing anchor returns `anchorNotFound`.
- `ContactCard/changes` - the account-wide walk
  (`contact_delta_since_any`; JMAP has no per-address-book filter on
  `/changes`). A card moved between address books is one update here,
  never a destroy. Unknown / evicted
  `sinceState` returns `cannotCalculateChanges`.
- `ContactCard/set` - create / update / destroy through
  `Fixture::mutate`, recording `contact_*` transitions (so a JMAP
  create surfaces in a follow-up Graph `contacts/delta`). Create
  mints `mock-contact-<n>` and pins the card's account from its
  `addressBookIds` folder, only once the card is known good (a refused
  create mints nothing). Every Card property applies per the write rule
  above. `addressBookIds` accepts a replacement object or member
  pointers. The client moves a card by replacing the map with the sole
  destination. The result must contain exactly one address book for
  the fixture `Contact`, else `invalidProperties`. Create and update
  require an existing address book in the request's `accountId`.
  Updating or destroying a card in another account returns `notFound`.

All reads scope by `accountId`. Still out of scope
(`unknownMethod`): `AddressBook/set`, `AddressBook/changes`,
`ContactCard/copy` and `ContactCard/queryChanges`.

## Constants worth knowing

- `BATCH_SIZE = 50` - `Email/query` limit, `Email/get` chunk size.
- `JMAP_MAX_CHANGES = 500` - `Email/changes` / `Mailbox/changes`
  batch cap. v1+ concern.
- `MAILBOX_CACHE_TTL = 60s` - client-side TTL on the mailbox list.
  Doesn't affect the wire protocol.

## Things the mock can return as null/empty without breaking sync

- `bcc`, `replyTo`, `inReplyTo`, `references`, `messageId`.
- `attachments` (empty array).
- `hasAttachment: false` paired with empty `attachments`.
- The non-mail capabilities (`submission`, `websocket`, `sieve`).
- `parentId`, `role`, `myRights`, `isSubscribed` on mailboxes.

## Things that WILL break sync if wrong

- Missing `state` on `Mailbox/get` or `Email/get` responses.
- Missing `id` or `threadId` on an email - parser errors on either.
- A non-personal account in `session.accounts()` - pulls the client
  into shared-account sync (which is the point of
  `is_personal = false`, but a single-account fixture must not stage
  one by accident).
- An owner-principal lookup that fails before returning a usable Get
  response leaves the owner email unset. A completed lookup with no
  email can use the account-name fallback.
- An `Email/query` server that ignores `anchor`/`anchorOffset`. The
  inventory walk anchors every page after the first on the previous
  page's last id. An empty page completes the walk, and a page that
  repeats the anchor fails it. Resolve the anchor against the filtered,
  sorted result set and return `anchorNotFound` when it is absent.

## Principals (RFC 9670)

Scope: resolving the OWNER EMAIL of a foreign / shared account, and
nothing else. `src/jmap_principals.rs`.

Bifrost plans owner-email resolution only when the session advertises
`urn:ietf:params:jmap:principals`. A foreign account with a `principalId`
in `urn:ietf:params:jmap:principals:owner` takes the `Principal/get`
path. With no id, Bifrost uses the account name when it accepts it
as a bare address with a dotted domain.

The request targets the session principals capability's
`accountIdForPrincipal` when supplied and otherwise uses the mail
account's principals view. The mock advertises principals in that
target account's `accountCapabilities` too. That satisfies Bifrost's
request capability check without a principals entry in `primaryAccounts`.

Shapes served:

```jsonc
// session capabilities
"urn:ietf:params:jmap:principals": {
  "currentUserPrincipalId": "principal-<caller account id>",
  "accountIdForPrincipal": "<caller account id>"
}
// per-account accountCapabilities, on EVERY account
"urn:ietf:params:jmap:principals:owner": {
  "accountIdForPrincipal": "<caller account id>",
  "principalId": "principal-<that account's id>"
}
```

`Principal/get` returns the RFC 8620 get envelope - `accountId`,
`state`, `list`, `notFound`, all four mandatory (`state` is the
requesting account's own token, RFC 8620 §5.1) - with each principal
projected as `{ id, type: "individual", name, email }`. `name` and
`email` are both the fixture `[[account]] name`, which is the account's
email address by mock-wide convention.

Principal ids derive from account ids (`principal-<account_id>`), so
the mapping is total and reversible with no fixture authoring.

The request account hosts the principal data. Lookup across the
fixture's account principals allows that account to return the owner
of a foreign mailbox.

Bifrost uses the email from the first returned principal. A completed
lookup with an empty list or a missing email uses the parsed account
name if available. An unavailable lookup, including a response that
fails to decode, leaves the owner email unset. The mock emits
`notFound` on every response. Bifrost accepts an omitted `notFound`
as an empty list.

Out of scope, and honestly `unknownMethod`: `Principal/set`,
`Principal/changes`, `Principal/query`, and the `ShareNotification`
family.

## Calendar surface

Ratatoskr's JMAP calendar sync drives a small subset
of the JMAP Calendars spec backed by JSCalendar (RFC 8984) event
objects. The wire shape needs:

- `Calendar/get` - no ids = list all. Reads `id`, `name`, `color`,
  `isDefault` and `myRights` per entry; ignores `isVisible` /
  `isSubscribed` / `sortOrder` but they must serialize cleanly.
  `timeZone` is the fixture calendar zone (UTC for none). `state` is
  read for the calendar-list state token; we reuse the fixture-level
  `state` here.
- `myRights` projects the fixture calendar role (`[[calendar]]
  access_role`, Google's vocabulary): an owner holds every right; a
  writer every one but `mayShare` and `mayDelete` (rights over the
  calendar itself); a reader `mayReadFreeBusy` and `mayReadItems`; a
  free/busy reader `mayReadFreeBusy` only. The client derives event
  create / update from `mayWriteAll` or `mayWriteOwn`, but event
  DELETE from `mayDelete`, so it reads a writer as unable to delete
  events; that reading is the client's, and the mock serves the draft's
  meaning. `CalendarEvent/set` refuses, per item with `forbidden`, a
  create in, an update of, a move out of or into, and a destroy in a
  calendar whose role writes no events (`CalendarRole::can_write_events`,
  the rule every calendar listener enforces). Reads are not gated:
  the role simulates write capability, not free/busy isolation.
- `Calendar/changes` - the shared `/changes` handler over
  `Fixture::jmap_changes` (see § "`/changes` paging"), an
  account-wide walk of the requesting account's change log.
- Event reads and writes resolve only events whose parent calendar is
  listed in the event's account. CalDAV DELETE unlists the calendar,
  so `CalendarEvent/get` and `/query` omit its events, and explicit
  reads, updates and destroys report `notFound` for their ids. Moving
  an event through `calendarIds` also requires a listed source.
  MKCALENDAR restores access to the retained events.
- `CalendarEvent/get` - no ids = list all. Returns JSCalendar
  objects with `id`, `uid`, `calendarIds`, `title`, `description`,
  `start` (LocalDateTime "%Y-%m-%dT%H:%M:%S" or "%Y-%m-%d" all-day:
  the wall clock the event was written at, see "Durations" below),
  `duration` (ISO 8601 as RFC 8984 1.4.6 applies it: whole days are
  nominal, added to the local start in the event's zone, then exact
  time; see "Durations" below), `timeZone` (the zone the
  event was written in, "UTC" for none and for every all-day event),
  `showWithoutTime` for all-day, `status` (confirmed, tentative
  or cancelled), optional `freeBusyStatus` (free or busy) and
  `privacy` (public, private or secret), and a single named location
  keyed by `loc1`. Cancelled events remain queryable and hydratable.
- `participants` contains address-derived keys and the stored roles,
  kind, response and `expectReply` where present. A participant can
  be the owner, an attendee, or both. The owner has key `org` and
  also supplies `organizerCalendarAddress`. The mock synthesizes an accepted
  response for an organizer with no authored or written response. Mailbox participants serve the
  decoded `email`, canonical `calendarAddress` and `sendTo.imip`.
  URI-only participants serve `calendarAddress` without a mailbox.
  Writes resolve `calendarAddress`, then `sendTo.imip`, then
  `email`. The iMIP form requires a single mailbox and no headers.
  Mailbox identity compares the unquoted local part exactly and the
  domain case-insensitively. The non-owner key derives from that
  identity with byte escaping, or a hash when it would exceed the
  JMAP Id limit. Duplicate identities get distinct suffixes in
  roster order and are ineligible for an ambiguous RSVP.
  The server-set `isOrigin` is true with no organizer or when the
  organizer's mailbox matches the account's own scheduling address
  under the mock's case-insensitive account lookup convention.
- `CalendarEvent/query` serves an `Email/query`-shaped envelope.
  Range reads send the viewer's `timeZone` and an AND filter of
  `inCalendar`, `after`, and `before`. The client widens the wall-clock
  bounds around clock transitions and sets `after` below the window
  start so a zero-duration event at the start can pass the strict
  comparison. After hydration it prunes candidates whose timed span or
  all-day dates are provably outside the original window. It relies on
  server selection for recurring and floating events and keeps a series
  whole when its master or an edited occurrence passes the guard.
  Search can use `text` and omit cancelled results after hydration.

  The mock accepts `position`, `limit`, `calculateTotal`, and
  `anchor` / `anchorOffset`. `calculateTotal` must be a boolean when
  supplied. The sort accepts `start`, `uid`, and `recurrenceId` in
  comparator order. `isAscending` defaults to true. Missing, null, or
  empty `sort` defaults to ascending `start`. Sort by the stored start
  of the series or single event, using instants for zoned events and
  UTC readings of all-day and floating labels. `uid` is the event id,
  compared using the common text collation rules.
  Every stored event ties on `recurrenceId`. When all comparators tie,
  the smaller id sorts first. A malformed comparator returns
  `invalidArguments` and an unsupported property or collation returns
  `unsupportedSort`. Resolve the anchor against the filtered, sorted ids.
  An anchor missing from those results returns `anchorNotFound`.

  Filters accept nested `AND`, `OR` and `NOT`. `NOT` matches
  when none of its children match. Every branch is validated before
  evaluation. Malformed operators return `invalidArguments`, and unknown
  conditions return `unsupportedFilter`.

  With `expandRecurrences` omitted or false, the query returns stored
  series ids. A true value returns `cannotCalculateOccurrences` with
  a description identifying expanded queries as unsupported, before
  validating the filter and even for a zero-width window. Other values,
  including null, return `invalidArguments`. The calendar account
  capability reports `maxExpandedQueryDuration: "PT0S"` because the
  JMAP surface only serves unexpanded queries.

  Each time predicate matches independently, as specified for unexpanded
  series in
  [JMAP Calendars draft-26 section 5.11.1](https://www.ietf.org/archive/id/draft-ietf-jmap-calendars-26.html#section-5.11.1).
  A live occurrence must end strictly after `after`, and a live
  occurrence must start strictly before `before`. A recurring series
  may therefore match even if no occurrence overlaps the window.
  Exclusions and overrides apply to each occurrence before evaluation.

  Bounds are JSCalendar `LocalDateTime`s (no suffix, upper-case `T`,
  fractional precision kept). Timed occurrence endpoints are read as
  civil labels in the query's `timeZone` (an IANA id, default `Etc/UTC`).
  Floating endpoints and durations are evaluated in that zone. All-day
  events compare their date labels at midnight. Gap labels are valid
  thresholds, and the repeated readings of a fold compare by their
  local digits. A `UTCDate`, a Unix integer, an unknown zone, or a null
  `timeZone` returns `invalidArguments`.
- `recurrenceRules`: every JSCalendar `RecurrenceRule` property is
  stored or refused (`invalidProperties`): a sub-daily `frequency`, a
  non-Gregorian `rscale`, a `skip` other than `omit`, a leap month, an
  unknown property, a second rule, or an RFC 5545 MUST-NOT
  combination is refused. A recurring event must start on a whole
  second and its exclusions name whole seconds.
- `CalendarEvent/changes` - the shared `/changes` handler over
  `Fixture::jmap_changes`: one account-wide walk (JMAP carries no
  calendar-id filter on `/changes`, and a per-calendar union would
  report a moved event destroyed). Unlisting a calendar reports
  its events as destroyed. Restoring it reports retained events as
  created to a client that last synced while they were hidden.
  A window spanning both steps reports surviving events as updated.
  Returns `cannotCalculateChanges` for unknown or evicted states, or
  when no safe transition boundary fits `maxChanges`. Unlisting
  a calendar and hiding its events is one transition.
  The final calendar's removal still sends the `CalendarEvent`
  WebSocket state change when it hides events.
- `CalendarEvent/set` - create / update / destroy. Mutations bump
  `Fixture::state` and record `event_*` transitions (same shape
  Graph and CalDAV writes use), so a JMAP create surfaces in a
  follow-up Graph `calendarView/delta`.
  The account advertises `maxCalendarsPerEvent: 1`,
  `mayCreateCalendar: false`, and `maxParticipantsPerEvent: 256`.
  The participant limit includes the organizer and applies to the base
  event and each occurrence's effective participant set.
  `minDateTime` and `maxDateTime` are inclusive UTC bounds,
  `1970-01-01T00:00:00Z` through `2099-12-31T23:59:59Z`.
  They cover the stored JSCalendar dates in `start`, the recurrence
  rule cutoff, explicit recurrence keys and override starts, and
  absolute alerts. All-day and still-floating values use their labels
  read as UTC. Durations and generated occurrences can extend beyond
  the bounds. An update may retain a staged out-of-range date in its
  original property or slot and may retain or reduce a staged
  over-limit participant count. A write exceeding these limits returns
  a per-item `invalidProperties` error.
  `timeZone` is stored (a known IANA id, else `invalidProperties`;
  `null`, JSCalendar's floating time, reads as UTC on write: the client's
  JMAP writer anchors a floating time to UTC itself and never sends
  it) and a timed `start` is read in it. Floating events: only CalDAV
  writes one; `/get` serves it with `timeZone: null` and its civil
  `start` when every endpoint floats, and as it reads in its
  calendar's zone when it mixes a floating and a zoned endpoint
  (JSCalendar has one `timeZone` and a duration, so it cannot spell
  the pair). `CalendarEvent/query` frames floating times in the
  query's `timeZone`. A write touching timing (`start`, `duration`,
  `timeZone`, `showWithoutTime`, `recurrenceRules`, or an override
  entry that moves time), and any write to a mixed event, first
  commits the event as it reads in its calendar's zone
  (`src/recurrence/floating.rs`); a title, participant or
  exclusion-only patch keeps it floating. An echo of a served
  `timeZone: null` with a new start therefore lands on UTC. A
  zone-only patch keeps the local `start` and moves the instant; a
  duration-only patch keeps the start instant exactly. A path patch
  `participants/{id}/participationStatus` resolves `{id}` through
  the same address-derived scheme `/get` emits, and is
  `invalidProperties` when it would store nothing: an id naming no
  participant, an address shared by several rows, another sub-property,
  or an unknown status. The owner can be addressed through `org`.
- Master and occurrence `locations` writes accept one named location.
  The projected key is `loc1`. Other location fields and additional
  locations are refused. `alerts` writes accept whole-second absolute
  UTC or signed relative triggers measured from the start or end, and
  `display` (the default) or `email` actions. The mock assigns
  `alert1`, `alert2`, and so on, reading existing `alertN` keys in numeric
  order before other keys in byte order. Relative offsets
  with weeks mixed with other units become nominal days plus exact time
  in iCalendar syntax. `null` or an empty map clears locations or
  the JMAP-visible alerts. Unrepresentable CalDAV alarms, including
  AUDIO, are omitted on reads and survive an alerts-map write. An
  unchanged visible alarm with the same projected key preserves
  its original VALARM lines or fixture-authored email fields, even when
  the duration spelling differs. Replacing or deleting a visible alarm
  removes its old VALARM data. CalDAV projects a new JMAP email alert
  with the owning principal as recipient and `Reminder` as subject
  and body. Occurrence alert echoes match the pre-write occurrence
  at its served slot. Removing the whole slot edit removes its
  alarm override.
  An omitted nested `@type` implies Location or Alert respectively.
  Alert metadata, enabled default alerts and paths below either map
  are refused.
- A successful whole `locations`, `alerts` or `participants` write
  returns the canonical property in the item's `created` or `updated`
  result when it differs from the supplied value. An occurrence map
  correction returns the enclosing `recurrenceOverrides` property
  when the stored slots have distinct projected keys. A cleared map
  reads as absent and is echoed as null when it needs a correction.
- Whole participant maps accept one owner and validate participant
  fields, role sets, kinds and responses. Occurrence writes must keep
  the series owner address. They can change its response. A
  `participationStatus` can be needs-action, accepted, declined,
  tentative or delegated.
- Create and update validate status, availability, privacy and known
  property shapes. An unsupported property is `invalidProperties`.
  An `excludedDates: null` compatibility clear is accepted, and
  unsupported exclusion rules fail the write. `uid` is assigned by
  the server and an update may echo it. `organizerCalendarAddress`
  must match the owner participant if supplied. A draft
  `recurrenceRule` object or a legacy `recurrenceRules` array is
  accepted, with reads using the legacy array. Supplying both fails.
  Occurrence overrides can assign status and availability. Privacy
  belongs to the whole series.
- `recurrenceRules` `until` - the stored RRULE keeps the kind it was
  written in: a timed series' `until` as the local reading it is
  (read in whatever zone the event has, so a zone-only patch carries
  the cutoff with the series, as it does `start`), an all-day
  series' as a date. `/get` serves a stored local reading as written,
  a UTC bound (written through CalDAV or Google) as the zone's wall
  clock at it, and a date as its midnight for an all-day series or
  its 23:59:59 for a timed one. `count` with `until` is refused.
- `recurrenceOverrides` - inclusions, exclusions and edited instances.
  An inclusion is an RDATE (the series is the start, the rule's
  instances and every inclusion; `count` and `until` bound the rule
  alone; inclusions alone make a series): `/get` emits it as
  `{ "<LocalDateTime>": {} }`, which the client reads as an RDATE. One key
  holds one value, so an excluded inclusion is served as the exclusion
  and an edited one as its patch. `/get` emits one
  `{ "<LocalDateTime>": { "excluded": true } }` per stored
  exclusion, keyed in the event's zone (midnight for all-day), which is
  what the client reads, and one PatchObject per edited instance (the per-slot override every calendar listener
  shares, `src/recurrence/overrides.rs`), keyed by the slot's generated
  wall clock and naming only what the edit set, each with its
  effective value: `start`, `duration` (only when the edit pinned the
  end), `title`, `description`, `locations`, `alerts`, the whole
  `participants` for a replaced list, or
  `participants/<id>/participationStatus` for one answer. Every
  property the patch does not name follows the master, as the store
  does. `/set` reads every key first (an existing instance by any of
  its wall-clock keys; otherwise a new one, which must be a whole
  second, midnight for an all-day series, and a wall clock the zone
  shows - a gap reading is refused - at or after the start), then sets
  that instance's state from the value: `null` clears its inclusion,
  exclusion and edit; `{}` or `{"excluded": false}` includes it (kept
  even when the rule also generates it, so the map reads back
  unchanged; served back as `{}`); `{"excluded": true}` excludes an
  instance the series holds and keeps any inclusion (`excluded: true`
  beside another property is refused); any other nonempty PatchObject
  with the properties above edits it (`"excluded": false` may stand
  beside it), including it when the rule does not generate that key
  (RFC 8984 4.3.5). A supplied `recurrenceOverrides` object replaces
  the whole map, and `null` clears it; since a map cannot spell an
  excluded inclusion, a supplied `{"excluded": true}` keeps the
  inclusion the event served under that same key (a fresh map cannot
  exclude an inclusion it never made). On update, a
  `recurrenceOverrides/<key>` path replaces one entry and a null path
  value removes that entry. Within the entry, null descriptions,
  locations, participants and alerts explicitly clear the occurrence's
  corresponding value. A `recurrenceRules` patch replaces only the
  rule (`null` and `[]` both remove it); a write that reshapes the
  series drops each edit and exclusion of a slot it no longer
  generates, and a series left with no rule and no inclusion keeps
  none. A patch that moves the zone or flips all-day re-reads every
  inclusion, exclusion and edit by the local key the client last saw;
  an inclusion that cannot be re-read (a gap, before the start), two
  inclusions or edits landing on one instance, or an edit landing on
  an exclusion refuse the write (send the whole map to drop such
  entries in the same request). A key cannot tell the two sides of a
  fold apart, so an inclusion on a fold's second side is refused on
  every surface. `CalendarEvent/query`'s `text` is a
  series test: it searches the master and every edited instance, apart
  from the time range.
- `ParticipantIdentity/get` (JMAP Calendars) - the client's RSVP asks it
  for the account's scheduling addresses and answers as the
  participant whose `calendarAddress` matches one. Each account has
  one identity, `{ id: "participant-<accountId>", name, calendarAddress:
  "mailto:<account name>", isDefault: true }`, scoped to the request's
  `accountId`; read only.

### Durations

A timed event's `duration` is read and written as RFC 8984 applies
it: the whole days are added to the start's WRITTEN wall clock in the
event's zone (the target resolved with the earlier offset of a fold
and past a gap), then the exact time. So `P1D` from noon the day
before a spring-forward ends at noon (23 elapsed hours) and `PT24H` at
13:00, and `P1D` from 02:30 on the spring-forward day itself ends at
02:30 the next day. With no days the exact time is added to the stored
start instant, so a start on a fold's second side keeps that side.

A `start` on the second side of a DST fold cannot be served as that
side: `start` is a LocalDateTime read in the named `timeZone`, and the
two sides show the same digits, which RFC 8984 resolves to the earlier
instant. The mock keeps the event's named zone and serves those digits,
so such a start reads back early by the fold's offset change. No JMAP write creates one (a
written `start` resolves to the earlier side); it arrives from an
authored fixture or another protocol's write. This is an accepted wire
limitation (the named zone is kept, never swapped for UTC). An END on
the second side is exact on the wire when the start is served
faithfully, since it is served as `start` plus `duration`; beside a
second-side start that already reads early, the end can read early
with it by the fold's offset change (an exact duration carries the
shift, a whole-day one counted from the same written clock does not).

The duration is kept as written (`Event.duration`): `/get` serves it
back unchanged (`PT24H` stays `PT24H`, `P1W` reads `P7D`), and every
occurrence of a series ends by it, its days counted from that
occurrence's own wall clock. An event whose end was written as an
instant (Graph, Google, CalDAV `DTEND`, a fixture `end`) reads back as
the exact span, `PT26H` rather than a nominal `P1DT1H`, since its
occurrences follow the exact span; an all-day event as its day count.
A start-only patch keeps a written duration and moves the end with
it.

A timed `start` written in a DST gap is stored at the resolved
instant, but the written clock is kept (`Event.written_start`): `/get`
serves `start` as written, and the series recurs at the written clock
(02:30 on the following Sundays, not 03:30).

Things that WILL break calendar sync if wrong:

- `cannotCalculateChanges` must use that exact error type string;
  ratatoskr checks for it in
  `sync_events_delta`'s error mapper to decide on a full re-sync.
- `start` must be a JSCalendar LocalDateTime (no Z suffix). RFC 3339
  with offset is parsed as a fallback in ratatoskr but the
  canonical wire form is local. On `CalendarEvent/set` the mock
  accepts ONLY that form for a timed `start` (normalised fraction
  kept; a `Z` / offset / jiff-superset shape is per-item
  `invalidProperties`), and a `recurrenceRules` `until` must be a
  whole-second LocalDateTime - a fraction, another shape or `null`
  is `invalidProperties` naming `recurrenceRules`, since the stored
  RRULE `UNTIL` has no fraction and dropping it would make the series
  endless.
- `CalendarEvent/set` accepts durations in weeks, days, hours,
  minutes, and seconds. Years and calendar months are rejected with
  `invalidProperties`. Seconds may have a nonzero fraction of up to
  nine digits with no trailing zero. Timed events retain fractional
  starts and durations on reads and when a patch moves the start.

## Headers, transport, status codes

- `POST /jmap/api` with `Content-Type: application/json` and a body
  shaped per RFC 8620 §3.3 (`{"using": [...], "methodCalls": [[name,
  args, callId], ...]}`).
- Response is `{"methodResponses": [[name, result, callId], ...],
  "sessionState": "<string>"}`.
- `sessionState` (every API response) and the session resource's
  `state` are the SAME token, `routes::session_state`: FNV-1a 64 over
  the canonical session document (projected for the fixture primary,
  base URL blanked), spelled `sess-<16 hex>`. Per RFC 8620 §2 / §3.4 it
  names the Session object, so it moves only when the session content
  does (an account added, a calendar / contacts capability flipping),
  never on a mail / calendar / contacts mutation. It is NOT the
  per-account data state (`{seed}.{N}`). The client compares the response
  value to the session's `state` by exact string equality. A mismatch
  marks the session stale and the account lifecycle requests a reopen.
  The WebSocket push channel carries only
  `StateChange` frames, which have no `sessionState`.
- The client's HTTP layer handles 401/redirects/retries - v0
  always returns 200 on the API endpoint.
- The session URL accepts `GET` and returns `application/json`.

## Cross-plan contract (resolved)

These were open questions until plans 1 and 3 were read; resolutions
recorded here so we don't have to fan out again. Full detail in
`orchestration.md`.

- **Readiness sentinel.** Brokkr's `wait_for_sentinel` is
  presence-only (returns `Appeared` / `BackstopExpired`). The
  sentinel's `JMAP <port>\n` line content is for plan-3-side port
  extraction, not for the watcher. Atomic write (temp + rename)
  required.
- **Endpoint env var name.** Default `RATATOSKR_TEST_JMAP_ENDPOINT`,
  overridable via `[ratatoskr] test_endpoint_env_jmap` in
  ratatoskr's brokkr.toml. We don't read it; the harness binary
  does. We just bind a port and report it via the sentinel.
- **Fixture directory contract.** No manifest file. Brokkr resolves
  `<fixtures_dir>/<name>.toml` and passes the path to us via
  `--fixture`. The fixture's internal `name = "..."` field is
  informational, not load-bearing.
