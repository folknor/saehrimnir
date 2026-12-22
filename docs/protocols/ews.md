# EWS and Autodiscover

Use EWS to [discover delegate mailboxes](#autodiscover-pox),
[read public folders](#public-folders), [move mail between stores](#moveitem-across-a-mailbox)
or [watch a mailbox](#streaming-notifications). For ordinary mailbox
reads and writes use [Microsoft Graph](graph.md). EWS item and folder
reads cover the organization-wide public tree only.

## Listener

Use `http://127.0.0.1:<GRAPH port>` from the
[readiness file](../orchestration.md). Append these POST paths directly
to the origin, without Graph's `/v1.0` prefix.

- `/autodiscover/autodiscover.svc` - SOAP Autodiscover
  (`GetUserSettings`).
- `/autodiscover/autodiscover.xml` - POX Autodiscover (delegate /
  shared-mailbox discovery).
- `/EWS/Exchange.asmx` - EWS operations.

Both Autodiscover paths also accept `/Autodiscover/Autodiscover.{svc,xml}`.
Path matching is case-sensitive. A fixture can add redirect-target paths under
`/autodiscover/`. See [Autodiscover redirects](#autodiscover-redirects).

By default the server also binds a separate EWS port. Set `--ews-port`
to choose a fixed port for it. It has no readiness entry. With
`--listeners`, `graph` includes the shared routes and `ews` selects the
separate port. Both serve the same data and subscriptions. Each advertises
its own URLs in Autodiscover.

EWS and Autodiscover accept request bodies up to **2 MiB** (2,097,152
bytes) by default on both ports. Larger bodies get HTTP 413 before
XML processing. If you are sending a batch, split it into smaller
requests and include the SOAP envelope in each size calculation.

SOAP operation responses use `text/xml; charset=utf-8`
wrapped in `<s:Envelope><s:Body>...</s:Body></s:Envelope>`.

By default any credential works. With `[oauth] enforce = true` both
mounts require an active bearer for EWS and Autodiscover. Failures have
an empty body and a `WWW-Authenticate` challenge. Missing credentials
give 401 `Bearer`, malformed bearer headers 400 `invalid_request` and
rejected tokens 401 `invalid_token`. See [OAuth](oauth.md).

## Try a public mail query

Load [ews-public-walk.toml](../../fixtures/ews-public-walk.toml).
POST this SOAP 1.1 document to `/EWS/Exchange.asmx` as `text/xml`.

```xml
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"
            xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
            xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <s:Body>
    <m:FindItem Traversal="Shallow">
      <m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape>
      <m:IndexedPageItemView BasePoint="Beginning" Offset="0" MaxEntriesReturned="2"/>
      <m:SortOrder>
        <t:FieldOrder Order="Ascending">
          <t:ExtendedFieldURI PropertyTag="0x0E23" PropertyType="Integer"/>
        </t:FieldOrder>
      </m:SortOrder>
      <m:ParentFolderIds><t:FolderId Id="poll"/></m:ParentFolderIds>
    </m:FindItem>
  </s:Body>
</s:Envelope>
```

Expect `edge` and `two` in that order, with `TotalItemsInView="5"`
and `IndexedPagingOffset="2"` on `m:RootFolder`. Send that offset
as the next `Offset` and repeat until `IncludesLastItemInRange="true"`.
The unnumbered item comes last. To fetch the first item's body, replace
the contents of `s:Body` with this operation.

```xml
<m:GetItem>
  <m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>
  <m:ItemIds><t:ItemId Id="edge"/></m:ItemIds>
</m:GetItem>
```

## EWS responses and errors

Send one operation per envelope. Dispatch looks for operation names
anywhere in the XML. `FindItem` and `UpdateItem` require a SOAP 1.1
envelope with a single operation in the messages namespace in `s:Body`.
For `FindItem`, supply exactly one `m:ParentFolderIds/t:FolderId`.
Use the namespaces above for typed `GetItem` requests too.

Check each `ResponseClass` and `ResponseCode`, even on HTTP 200.
For example, a mixed `GetItem` can return `NoError` for the first
selector and `ErrorItemNotFound` for the second. An unrecognized
operation returns HTTP 500 with an `s:Client` SOAP fault.

The base `ResponseMessageType` sequence puts `MessageText`, when
present, before `ResponseCode`. `DescriptiveLinkKey`, when present,
follows the code. Operation-specific elements follow the base
sequence. `GetItem` errors carry an empty `Items` container and
`GetAttachment` errors carry an empty `Attachments` container. See the
[MS-OXWSCDATA messages schema](https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-oxwscdata/8ce741e4-209d-4719-a56a-4852840b43db).

On either port the [request log](../request-log.md) records recognized
operations as protocol `ews`, command such as `POST /EWS FindItem`, and
empty detail. An unknown operation and an authentication refusal leave
no such row. Canonical Autodiscover commands use the lowercase path
for the selected dialect. Other Autodiscover paths log as requested,
even on a 404. Graph announce triggers and Graph latency do not apply.
In the on-disk log, response rows identify the listener, so an EWS
request on the Graph port has a `graph` response row.

## Autodiscover (GetUserSettings)

POST a `GetUserSettingsRequestMessage` to
`/autodiscover/autodiscover.svc`. Use one mailbox per call. The mock
reads the first `Mailbox` and returns one `UserResponse` inside
`GetUserSettingsResponseMessage`. An ordinary settings response gives
`NoError` at both levels.

| Setting | When returned | Value |
|---|---|---|
| `ExternalEwsUrl` | Always | This listener's base URL plus `/EWS/Exchange.asmx` |
| `PublicFolderInformation` | Requested and `Mailbox` has a domain | `PFMailbox1@<domain>` |
| `AutoDiscoverSMTPAddress` | Requested | The requested address, except for a replica address as described below |

To discover the public folder content mailbox, request
[the replica list](#browse-and-fetch-items) with `GetFolder`. Decode
the GUID and ask for `AutoDiscoverSMTPAddress` with
`<GUID>@<domain>` as the mailbox. Braces are optional and GUID case
does not matter. Every replica resolves to `PFMailbox1@<domain>`,
the same mailbox as the hierarchy.

Other settings, including `CasVersion`, `InternalRpcClientServer` and
`ExternalMailboxServer`, are omitted without an entry in `UserSettingErrors`.

## Autodiscover POX

POST a plain XML `Autodiscover` request to
`/autodiscover/autodiscover.xml`. The first `EMailAddress` selects an
account by case-insensitive match on `[[account]] name`. Missing and
unknown addresses select the primary. Declare a second account to test
delegate discovery.

- `User` carries `DisplayName`, `EMailAddress` and `LegacyDN`.
- `Account/Protocol` has type `EXCH` and advertises `EwsUrl` and
  `EmwsUrl` on the receiving listener. The mock includes `OABUrl`
  but does not serve an offline address book there.
- Look under `Account/AlternativeMailboxes` for one `AlternativeMailbox`
  per other account in fixture order. Each has type `Delegate`,
  `DisplayName`, `SmtpAddress`, `OwnerSmtpAddress`, `LegacyDN` and
  `Server`. The wrapper is present even when there are no delegates.

## Autodiscover redirects

Use [autodiscover_redirect rows](../fixture-format.md#autodiscover-redirects-optional)
to stage address or URL redirects. The four standard paths and any
relative `endpoint` or `redirect_url` in a row are served. Other
paths under the two Autodiscover prefixes give a bare 404.

The body determines the dialect even on redirect targets.
`GetUserSettingsRequestMessage` selects SOAP, otherwise an
`Autodiscover` element selects POX. If neither appears, a path ending
in `.xml` returns HTTP 400 with POX `ErrorCode` 600. Other served paths
return an HTTP 500 SOAP fault.

The requested address must match `mailbox` case-insensitively. An
exact `endpoint` match wins. A row without `endpoint` applies only
to the four standard paths. With no matching row the target returns
ordinary settings. Redirects are XML responses on HTTP 200.

- SOAP keeps `NoError` at response level. Read `RedirectAddress` or
  `RedirectUrl` in the user's `ErrorCode` and the target in `RedirectTarget`.
- POX returns `Account/Action` of `redirectAddr` or `redirectUrl`
  and the corresponding `RedirectAddr` or `RedirectUrl` element.

A relative URL must start with `/autodiscover/` and contain only
unreserved ASCII path segments. The mock prefixes it with this
listener's base URL. Absolute URLs are returned verbatim without
mounting the target. Redirect loops are served as authored.

## Public folders

Declare `[[public_folder]]` with `folder_class` (default `IPF.Note`,
returned as `t:FolderClass`). Add `[[public_item]]` for mail, or use
`[[public_event]]` and `[[public_contact]]` in the corresponding typed
folders. A folder cannot mix these typed rows with `[[public_item]]`.
See the [fixture format](../fixture-format.md#ews-public-folders-optional).
All accounts share the
same tree, rights and read state. XML entities in ids, ChangeKeys and
category strings are decoded.

### Browse and fetch items

Start with `FindFolder`. The default `Shallow` traversal lists
top-level folders when the parent is omitted or given as
`DistinguishedFolderId Id="publicfoldersroot"`. Supply an explicit
`FolderId` for direct children. An unknown parent gives an empty
list. `Traversal="Deep"` returns the entire tree regardless of
parent, in fixture order without paging.

Each `t:Folder` carries `FolderId` with `ChangeKey`, `ParentFolderId`
(`publicfoldersroot` at the top), `FolderClass`, `DisplayName`,
`TotalCount`, `ChildFolderCount` and `EffectiveRights`.

`GetFolder` reads explicit `FolderId` elements only. Each gets its own
`GetFolderResponseMessage` with the same folder fields or
`ErrorFolderNotFound`. To read `PR_REPLICA_LIST`, include
`<t:ExtendedFieldURI PropertyTag="0x6698" PropertyType="Binary"/>`
in `AdditionalProperties`. The returned `ExtendedProperty` precedes
`EffectiveRights`. Its `Value` is base64 of the NUL-terminated ASCII
string `{5AE4B1D2-0000-4000-8000-5AE4B1D20001}`.

Use `FindItem` on a single folder, then `GetItem` by `ItemIds/ItemId`.
An unknown folder gives `ErrorFolderNotFound`. Each item selector
gets its own `GetItemResponseMessage`. A missing item gives
`ErrorItemNotFound` and an invalid selector in a parsed request
gives `ErrorInvalidIdMalformed`. If SOAP parsing fails, the mock
still reads `ItemId` values for mail. A malformed request naming
a typed item or `RecurringMasterItemId` gives `ErrorInvalidRequest`.

### Public mail fields

A `[[public_item]]` inherits its class from its folder.
`IPF.<X>` becomes `IPM.<X>`, with `IPM.Note` as fallback.
The result is `t:CalendarItem` for `IPM.Appointment` and subclasses,
`t:Contact` for `IPM.Contact` and subclasses, otherwise `t:Message`.

- `FindItem` with `IdOnly` gives `ItemId` and requested supported
  fields. The default adds `ItemClass`, `Subject`, `DateTimeReceived`
  when present, nonempty `Categories` and `Flag`. Request
  `item:DateTimeCreated` or use `AllProperties` for creation time.
  Only `t:Message` includes `From` and `IsRead`, even when requested.
- `GetItem` ignores `BaseShape` for mail. It includes the fields
  above, `ParentFolderId`, `Body`, `HasAttachments` and attachment
  metadata when present. Each `FileAttachment` includes `AttachmentId`,
  `Name`, `ContentType`, optional `ContentId`, `Size` and `IsInline`.
  Only messages include `ToRecipients`.
  Unstaged timestamps are omitted. `body_html` wins as escaped
  `BodyType="HTML"` text, otherwise `body_text` gives `BodyType="Text"`.
- `GetAttachment` takes `AttachmentIds/AttachmentId` and returns
  base64 bytes in `t:Content`. Public attachment blob ids must be
  unique across the tree. An unknown id gives
  `ErrorInvalidAttachmentId` for that entry.

With [`quirks.ews.legacy_message_addresses`](../fixture-format.md#server-quirks),
legacy `[[public_item]]` rows in calendar and contact folders can also
carry message addresses. `FindItem` includes `From` by default or when
requested. `GetItem` includes `From` and `ToRecipients`. `IsRead` remains
message-only. The separate public calendar and contact models are
unaffected.

### Public mail polling

Mail `FindItem` evaluates a `Restriction` over `item:DateTimeReceived`,
`item:DateTimeCreated`, and the integer extended property `0x0E23`.
The supported expressions are nonempty `And`, unary `Not`, `Exists`,
and `IsGreaterThanOrEqualTo` against a constant. For the comparison,
place the field first, followed by `t:FieldURIOrConstant` containing
`t:Constant Value="..."`. Timestamp bounds are compared as instants.
Include a `Z` or numeric offset on timestamp bounds here and in
`CalendarView`. A missing field fails `Exists` and compares false.

One ascending `SortOrder` key may name any of the same three fields.
Missing keys sort last. Equal keys and requests without a sort keep
fixture order. `IndexedPageItemView` accepts `BasePoint="Beginning"`,
an offset, and a positive `MaxEntriesReturned`. Filtering and sorting
precede slicing. `TotalItemsInView` counts all matching rows, and
`IndexedPagingOffset` is the next offset on a non-final page.
Without a view the mock returns every match in one page.
Malformed or unsupported restrictions and sort keys return
`ErrorInvalidRequest`, as do invalid indexed page parameters.

When `AdditionalProperties` requests `0x0E23` with
`PropertyType="Integer"`, numbered rows carry it as a direct
`ExtendedProperty` of the item. Only staged article numbers are
emitted. Unsupported additional properties are ignored.

### Public calendar and contact reads

Use [ews-public-pim.toml](../../fixtures/ews-public-pim.toml) to try
`IPF.Appointment` and `IPF.Contact` folders. Subclasses work too.
Writes to typed public items are refused.

- Calendar range reads use `FindItem` with `CalendarView`. The mock
  collects singles and fixture-staged occurrences and exceptions whose
  effective intervals overlap the half-open window. A zero-duration
  event matches when its start falls inside the window. `StartDate`
  must precede `EndDate`, `MaxEntriesReturned` must be positive,
  and the folder must be a public calendar. Omit `Restriction`.
  Rows sort by effective start, then id. When the result exceeds
  the requested limit, `IncludesLastItemInRange` is false.
  There is no next offset for a truncated range. Raise the cap or
  split the window and deduplicate overlapping items by id. Recurring
  masters appear only in stored-item reads. `GetItem` can return
  the master rule. The mock does not expand it. Stage each instance
  explicitly in the fixture.
- Calendar search and contact list/search can use `IndexedPageItemView`
  with `BasePoint="Beginning"`, an offset, and a positive
  `MaxEntriesReturned`. The mock filters before slicing in declaration
  order, reports the filtered count, and supplies an advancing
  `IndexedPagingOffset` on non-final pages. Omit the view for all
  matching stored items. Do not combine indexed and calendar views.
  Calendar search sees singles and masters. Contact lists and
  searches include distribution lists as
  `t:DistributionList`. These expose only the id, class, display name
  and, on `GetItem`, notes.
- Use `Contains` with `ContainmentMode="Substring"` and
  `ContainmentComparison="IgnoreCase"` alone or under one `Or`.
  Calendar search matches subject, location and plain body. Contact
  search matches display name, given name, surname, notes (`item:Body`)
  and the requested indexed email field
  (`EmailAddress1` through `EmailAddress3`). Use `t:IndexedFieldURI`
  with `FieldURI="contacts:EmailAddress"` and the desired `FieldIndex`
  for an email search. An unsupported restriction or invalid view
  returns `ErrorInvalidRequest`.
- `IdOnly` includes `ItemId` and the requested additional fields.
  Supported fields include item class, calendar item kind, contact names,
  company, job title and keyed email, phone and address dictionaries.
  Email entries preserve the staged `RoutingType`. Request the
  dictionary with a `FieldURI` such as `contacts:EmailAddresses`.
  Only `GetItem` includes body text, even with `AllProperties`.
- `GetItem` returns one message per selector in request order, including
  missing ids. `ItemId` hydrates a stored item or staged instance.
  `RecurringMasterItemId OccurrenceId="..."` resolves an instance to its
  same-folder master. `GetItem` returns requested calendar or
  contact fields, including plain-text body or notes. Calendar times and
  `OriginalStart` are instants and the item reports its named zone.

Typed rows require the corresponding folder class and have stable
ChangeKeys. `FindFolder` and `GetFolder` count singles, masters and
contact rows in `TotalCount`. The legacy mail-shaped `[[public_item]]`
remains available for existing fixtures that use a non-mail folder
class to exercise the mail path.

### Effective rights

Set `effective_rights` on each `[[public_folder]]`. The default is
read-only. The response lists `CreateAssociated`, `CreateContents`,
`CreateHierarchy`, `Delete`, `Modify`, `Read` and `ViewPrivateItems`.
Try [ews-public-writes.toml](../../fixtures/ews-public-writes.toml)
for folders with different rights.

| Operation | Required rights |
|---|---|
| `FindFolder`, `GetFolder` | None, even for rights metadata |
| `FindItem` | `Read` on the requested folder |
| `GetItem`, `GetAttachment` | `Read` on the item's current folder, including for an occurrence or a moved attachment |
| `UpdateItem` | `Modify` |
| `DeleteItem` | `Delete` |
| `MoveItem` | `Delete` at the source and `CreateContents` at the destination, on the public side or sides |

A denial gives `ErrorAccessDenied`, per selector when there are several.
Write rights are checked independently of `Read`.

Treat `ChangeKey` as an opaque version specific to the item or folder.
An effective update changes the item's key even if the edit restores
an earlier value. A read or no-op update keeps it. Folder keys remain
stable when item counts change. The synthetic `publicfoldersroot`
parent has `ChangeKey="CK-root"`.

### Writes (UpdateItem / DeleteItem / MoveItem)

Each requested item gets its own response message in request order.
A refusal affects only that item. Error messages carry no item identity.

Only mail with class `IPM.Note` or a subclass is writable. Public
calendar and contact writes return `ErrorInvalidOperation`.

For `UpdateItem`, send one `m:ItemChanges` containing one or more
`t:ItemChange` elements. A missing, repeated or empty `m:ItemChanges`
gives `ErrorInvalidRequest`. In each change put `t:ItemId` followed by
`t:Updates`. Each `t:SetItemField` inside `t:Updates` takes a
`t:FieldURI` followed by the corresponding value.

| `FieldURI` | Value |
|---|---|
| `message:IsRead` | `t:Message` with `IsRead` of `true`, `false`, `1` or `0` |
| `item:Flag` | `t:Item` with one `Flag/FlagStatus` of `Flagged` or `NotFlagged` |
| `item:Categories` | `t:Item` with `Categories/String` entries. Whitespace is preserved |

`t:DeleteItemField` clears `item:Categories` only. The mock processes
all sets before category deletions, regardless of order.

An unknown action in `t:Updates`, including `t:AppendToItemField`,
rejects the entire `t:ItemChange` with `ErrorInvalidPropertySet`.
The same applies to an empty update, unsupported field path or invalid
field value. Even valid edits in that change leave the item and its
`ChangeKey` untouched. Other changes in the request still run.

With [`quirks.ews.partial_update_item`](../fixture-format.md#server-quirks),
the server skips unknown actions in the EWS types namespace when the
same `t:Updates` contains at least one supported edit. For example,
setting `IsRead` and appending a category can return `NoError` with only
the read flag changed. Check both fields with `GetItem`. An unknown
action alone, a foreign action namespace or a malformed set or delete
still rejects the whole change. Rights and key checks still apply.

Only `ConflictResolution="NeverOverwrite"` checks the item key.
A missing or blank key gives `ErrorChangeKeyRequiredForWriteOperations`
and a stale one gives `ErrorIrresolvableConflict`. `AlwaysOverwrite`
and requests omitting `ConflictResolution` accept keyless writes.
Success returns the same id and the current key in `Items`.

- `DeleteItem` permanently deletes for every `DeleteType`. Replies
  omit `Items`. A missing item gives `ErrorItemNotFound`.
- `MoveItem` between public folders gives the item a fresh `pubitem-N`
  id. Set `ReturnNewItemIds` to `true` or `1` to receive it in `Items`,
  otherwise `Items` is empty. A same-folder move checks rights but
  keeps the id. A different destination item class gives
  `ErrorMoveCopyFailed`. An unknown destination gives `ErrorFolderNotFound`.

After moving to another folder or deleting, the old id stops resolving.
Public-to-public moves keep attachment ids. Once there is no live
public owner, `GetAttachment` returns `ErrorInvalidAttachmentId`.

Changes confined to public folders produce no mailbox delta or push
notifications. Poll to observe them. `POST /test/fixture/reset` on the
JMAP listener restores the original items, keys and ids.

### MoveItem across a mailbox

`MoveItem` accepts a public folder and a mailbox folder as opposite
ends of a move. Use [Graph ID translation](graph.md#translateexchangeids) to get
the mailbox handle. Put the destination in `m:ToFolderId/t:FolderId`,
the sources in `m:ItemIds/t:ItemId` and request
`<m:ReturnNewItemIds>true</m:ReturnNewItemIds>` to learn the
replacement ids. See [ews-mixed-moves.toml](../../fixtures/ews-mixed-moves.toml).

A mailbox folder handle is `ews.` plus the lowercase hex of its
REST id. By default a moved message has a decimal move count suffix. Use the
current `ItemId` to avoid `ErrorItemNotFound`. A `FolderId` accepts
only the base handle, even if a message shares the REST id. Public
ids cannot start with `ews.`. Only public-folder rights are checked.
The mailbox handle selects the mailbox even when its account differs
from the bearer's.

**Mailbox to public folder.** The destination needs `CreateContents`
and a mail class. The new `pubitem-N` retains the whole message,
including Cc, Message-ID, raw MIME and headers. Its public fields
reflect `$seen`, `$flagged` and non-system keywords as `IsRead`,
`Flag` and `Categories`. Attachments get unique public ids based on
`pubitem-N.<blob>`. The original disappears from every mailbox
membership across protocols. IMAP retires each UID.

**Public folder to mailbox.** The source needs `Delete`. The public
item disappears and the destination account sees a new `mock-email-N`
message. `ReturnNewItemIds` gives its EWS handle.

- A previously carried message recovers its original content and
  mailbox attachment ids. If a live attachment in the destination
  account uses the same id for different bytes, the move returns
  `ErrorInvalidOperation` and leaves the public item in place.
  Identical bytes are allowed. A conflict with a live or reserved
  generated blob id in any account also blocks the move with the
  same error.
- Otherwise the message uses the public subject, sender, To, bodies
  and attachments with new ids based on `mock-email-N.<blob>`. Both
  sent and received times use `received_at` or fall back to `created_at`.
- In either case, keywords come from current read and flag state plus
  categories. Previous system flags such as `$draft` and `$deleted`
  are lost. A category starting with `$` gives `ErrorInvalidOperation`.
  The destination account determines the thread. Reaction state and
  upload associations are cleared.

## Streaming notifications

Use the same SOAP envelope as [the mail example](#try-a-public-mail-query)
with a fixture that has an Inbox, such as
[graph-search.toml](../../fixtures/graph-search.toml). Send this
operation before making the [Graph example move](graph.md#mail-delta)
to receive a `MovedEvent` on the next poll.

```xml
<m:Subscribe>
  <m:StreamingSubscriptionRequest>
    <t:FolderIds><t:DistinguishedFolderId Id="inbox"/></t:FolderIds>
    <t:EventTypes>
      <t:EventType>NewMailEvent</t:EventType>
      <t:EventType>ModifiedEvent</t:EventType>
      <t:EventType>MovedEvent</t:EventType>
    </t:EventTypes>
  </m:StreamingSubscriptionRequest>
</m:Subscribe>
```

Pass the returned id in
`m:GetStreamingEvents/m:SubscriptionIds/t:SubscriptionId`. The poll
returns immediately even with `ConnectionTimeout`. After a successful
drain, polling again without a change gives an empty heartbeat.

### Subscription lifecycle

- `Subscribe` registers the bearer-resolved account's mailbox folders and
  event types and returns a minted `SubscriptionId`. Missing or
  unrecognized credentials default to the primary account when
  enforcement is off. Explicit folders use
  the handles returned by Graph `translateExchangeIds` or distinguished
  names backed by fixture mailbox roles (including `inbox`, `sentitems`,
  `deleteditems`, and `junkemail`). The distinguished name `msgfolderroot`
  selects the account's synthetic mailbox root. The root's event handle is
  `ews.<lowercase hex of account id>.root` and is also accepted as an explicit
  `FolderId` for that account. Graph translation covers fixture records.
  Unknown, public and foreign folders return `ErrorFolderNotFound`, as
  does a request naming no folder without `SubscribeToAllFolders`.
  `SubscribeToAllFolders="true"` or `"1"` covers all mailbox folders.
  Explicit ids are checked even with all folders selected. Missing
  `StreamingSubscriptionRequest` or no nonblank `EventType` gives
  `ErrorInvalidArgument`. Event names match exactly. Unknown names
  are accepted but never deliver.
- `GetStreamingEvents` validates every requested id before draining queues.
  Repeated ids count once at their first occurrence. A successful poll
  emits `ResponseCode`, `Notifications` (one `t:Notification` per subscription
  with queued events, in request order), then `ConnectionStatus=OK`. An
  empty queue produces an empty `Notifications` heartbeat. A failing poll
  leaves every queue intact. It lists nonempty failed ids in request
  order in `ErrorSubscriptionIds`, omitting the element if there are
  none, then returns `ConnectionStatus=Closed`. Unknown ids and empty
  collections give `ErrorInvalidSubscription`. Empty ids fail the poll
  without being echoed. Under bearer enforcement, foreign subscriptions
  fail with `ErrorSubscriptionAccessDenied`, which takes precedence if
  the same poll also contains an invalid id.
- `Unsubscribe` removes the subscription and its queue. An unknown id
  gives `ErrorInvalidSubscription`. With bearer enforcement it returns
  `ErrorSubscriptionAccessDenied` for another account's subscription.
  With enforcement off, poll and unsubscribe accept a subscription
  id from any account.

A fixture reset removes all subscriptions and queues. Subscribe again
after reset.

### Which events arrive

The mock emits `NewMailEvent`, `CreatedEvent`, `ModifiedEvent`,
`DeletedEvent` and `MovedEvent`. It determines item events from the mailbox
memberships at the two ends of each transition. Each item event carries
`ItemId` and `ParentFolderId` as they were at that transition.
All events carry a `Watermark` derived from account state and event
ordinal. `TimeStamp` is 2026-01-01 at midnight UTC plus the account's
transition count in seconds.

A newly delivered item adds `NewMailEvent` to its
`CreatedEvent` in each receiving folder other than Sent or Drafts, unless
the message carries `$draft` (ignoring ASCII case).
A single-folder move within an account
produces `MovedEvent` with both folder ids. A move and flag change in the
same transition produce one move event. Other membership changes produce creates
and deletes per affected folder, and an item still in a folder produces a
modify event when the transition touches it.

With [`quirks.ews.stable_move_ids`](../fixture-format.md#server-quirks)
enabled, a mailbox folder change keeps the base message handle.
`ItemId` and `OldItemId` are identical and the folder ids still differ.
Public-folder moves keep their usual rules.

By default, as in [Exchange message moves](https://learn.microsoft.com/en-us/exchange/client-developer/exchange-web-services/how-to-move-and-copy-email-messages-by-using-ews-in-exchange),
`OldItemId` identifies the source and `ItemId` gives the replacement.
The mock keeps the Graph REST id and adds `.1`, `.2`, and so on to the
base EWS handle on successive moves, including moves back. Only a
committed single-folder move in the same account advances this count.
Both handles are captured when the event is queued. A poll after two
moves shows the first replacement as the second move's `OldItemId`.
Graph `translateExchangeIds` and EWS `MoveItem` resolve only the latest
handle as a message. Moves between public folders use separate ids and
produce no mailbox notifications.

Folder-object events compare the committed mailbox records before and after
the transition. Creation emits `CreatedEvent`, deletion emits `DeletedEvent` with
the previous parent, and a changed parent emits `MovedEvent` with
`FolderId`, `ParentFolderId`, `OldFolderId`, and `OldParentFolderId`.
A move with a simultaneous rename emits one move event. Other changed
mailbox properties emit `ModifiedEvent`. Top-level folders use the
account's mailbox root as the parent. Unchanged mailbox records, including
count-only changes and UID resets, produce no folder event. Folder events
follow item events from the same transition and share their watermark sequence.

Delivery is limited to requested event types and folders. Explicit
subscriptions match the immediate parent at either end of a move, and
folder-object events also match a subscription to the changed folder itself.
Each matching event is queued once per subscription. Folder subscriptions
are nonrecursive.

Each successful poll returns one complete SOAP document.
The response uses the
[MS-OXWSNTIF messages schema](https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-oxwsntif/8aa7c9c7-e3c3-4dd5-93d9-32b4a4981ce0).

## Out of scope

- `CreateItem`, `CreateFolder`, other folder writes, and
  `SyncFolderHierarchy` / `SyncFolderItems`.
- Pull and push subscriptions, and held-open `GetStreamingEvents` polls.
- DNS Autodiscover stages (SRV and CNAME).
- Mailbox-to-mailbox `MoveItem` (returns `ErrorInvalidOperation`).
- NTLM and Basic auth.
