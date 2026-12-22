# EWS and Autodiscover

Sæhrimnir serves public folders, cross-store mail moves, Autodiscover and
streaming notifications over Exchange Web Services.

## Listener

The standalone listener is enabled with `--ews-port` and emits no
readiness sentinel line. Both mounts serve these POST endpoints:

- `/autodiscover/autodiscover.svc` - SOAP Autodiscover
  (`GetUserSettings`).
- `/autodiscover/autodiscover.xml` - POX Autodiscover (delegate /
  shared-mailbox discovery).
- `/EWS/Exchange.asmx` - EWS operations.

Both Autodiscover paths also accept `/Autodiscover/Autodiscover.{svc,xml}`.
Path matching is case-sensitive. A fixture can add redirect-target paths under
`/autodiscover/` (see "Autodiscover redirects").

### Also mounted on the Graph listener

The same routes are merged into the Graph listener, so every path
above answers identically on the Graph port. Each mount builds EWS and
Autodiscover URLs from its own base URL. Bearer
enforcement (below) is identical on both mounts. EWS requests log
under the `ews` protocol tag; on the Graph port they do not produce a
`graph`-tagged request row, fire announce triggers or take the
`graph` latency knob.

SOAP operation responses use `text/xml; charset=utf-8`
wrapped in `<s:Envelope><s:Body>...</s:Body></s:Envelope>`.

Auth follows the fixture's `[oauth] enforce` switch like every other
HTTP listener. Off (the default): accept-all, and a streaming
`Subscribe` resolves its account from the bearer if one is present,
else the primary account. On: every EWS and Autodiscover route
answers a request without an active bearer with an empty body and the
status and `WWW-Authenticate` challenge of its refusal class (401 bare
`Bearer` with no credentials, 400 `invalid_request` for a malformed
Bearer header, 401 `invalid_token` for a rejected token). See
[OAuth](oauth.md) for the HTTP auth contract. Under enforcement, a
streaming subscription is also owner-only.

## Autodiscover (GetUserSettings)

`POST /autodiscover/autodiscover.svc` with a
`GetUserSettingsRequestMessage` returns a `GetUserSettingsResponse`
carrying `ErrorCode = NoError` and these `UserSetting`s:

- `ExternalEwsUrl = <this listener>/EWS/Exchange.asmx`, even
  when omitted from the requested settings.
- `PublicFolderInformation`, when requested and the asked Mailbox has a
  domain: the public-folder hierarchy mailbox,
  `PFMailbox1@<domain of the asked Mailbox>`.
- `AutoDiscoverSMTPAddress`, when requested: for the synthetic replica
  address `<PF mailbox GUID>@<domain>` (braces optional, GUID compared
  case-insensitively) the public-folder mailbox
  `PFMailbox1@<domain>`; for any other address, the address itself.

The hierarchy address and every public folder replica resolve to the
same synthetic mailbox. Other settings, including `CasVersion`,
`InternalRpcClientServer` and `ExternalMailboxServer`, are omitted
without a `UserSettingErrors` entry.

## Autodiscover POX (delegate / shared-mailbox discovery)

`POST /autodiscover/autodiscover.xml` with a POX `<Autodiscover>`
request returns the requesting account and its delegate mailbox entries.

The `<EMailAddress>` in the request selects the requesting account
(matched case-insensitively against the declared `[[account]]` names;
an unknown address falls back to the primary). The response carries:

- `<User>` - DisplayName / EMailAddress / LegacyDN for that account.
- `<Account><Protocol>` - an `EXCH` protocol block with `EwsUrl` /
  `EmwsUrl` built from this mount's base URL.
- `<AlternativeMailboxes>` - one `<AlternativeMailbox>` per declared
  account *other* than the requesting one, each with
  `Type = Delegate`, DisplayName, SmtpAddress, OwnerSmtpAddress,
  LegacyDN, Server. This is the shared-mailbox projection: declare a
  second `[[account]]` and it shows up here.

Deviation from the published POX schema, deliberate: real POX emits
repeated bare `<AlternativeMailbox>` children of `<Account>` with no
container element. The mock wraps them in an `<AlternativeMailboxes>`
container (the name the SOAP `AlternateMailboxes` setting uses); a
parser walking by local name sees the entries unchanged.

A body that is not an Autodiscover request gets the POX in-band error
document (HTTP 400, `<ErrorCode>600</ErrorCode>`), not a SOAP fault -
POX is not SOAP and is not envelope-wrapped.

## EWS response errors

The base `ResponseMessageType` sequence puts `MessageText`, when
present, before `ResponseCode`. `DescriptiveLinkKey`, when present,
follows the code. Operation-specific elements follow the base
sequence. `GetItem` errors carry an empty `Items` container and
`GetAttachment` errors carry an empty `Attachments` container.
[MS-OXWSCDATA messages schema](https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-oxwscdata/8ce741e4-209d-4719-a56a-4852840b43db)

## Public folders

Backed by the fixture `[[public_folder]]`, `[[public_item]]`,
`[[public_event]]` and `[[public_contact]]` tables (org-wide, no account
scope). Dispatch on `/EWS/Exchange.asmx` is by
operation local name anywhere in the body, in a fixed priority order,
not by parsing the first `soap:Body` child.
Request-side ids, ChangeKeys and category strings are entity-decoded.

- `FindFolder` - `Traversal="Deep"` returns the whole tree;
  `Shallow` (default) returns the children of the named parent
  (`DistinguishedFolderId Id="publicfoldersroot"` or an absent parent
  -> top-level folders; an explicit `FolderId Id="..."` -> that
  folder's children). Each `t:Folder` carries `FolderId` (+ opaque
  `ChangeKey`), `ParentFolderId` (`publicfoldersroot` for a top-level
  folder), `FolderClass`, `DisplayName`, `TotalCount`,
  `ChildFolderCount`, and `EffectiveRights`. Element order follows the
  EWS `t:FolderType` sequence.
- `GetFolder` - one `GetFolderResponseMessage` per `FolderIds/FolderId`,
  each carrying the same `t:Folder` projection as `FindFolder`. When the
  request's `AdditionalProperties` names `ExtendedFieldURI
  PropertyTag="0x6698"` (`PR_REPLICA_LIST`), the folder also carries an
  `ExtendedProperty` before `EffectiveRights`. Its base64 `Value` is
  the NUL-terminated ASCII `{GUID}` of the public-folder mailbox.
  An unknown id returns `ErrorFolderNotFound` for that entry.
- `FindItem` lists items in the single `ParentFolderIds/FolderId`.
  On the mail path, `IdOnly` emits `ItemId` and any requested fields
  from the supported projection. The default projection also includes
  ItemClass, Subject, DateTimeReceived when present, Categories when
  nonempty, and Flag. Only `t:Message` rows include From and IsRead.
  Legacy `[[public_item]]` rows projected as `t:CalendarItem` or
  `t:Contact` omit both even when explicitly requested. See Microsoft's
  [default item properties, table 3](https://learn.microsoft.com/en-us/exchange/client-developer/exchange-web-services/property-sets-and-response-shapes-in-ews-in-exchange).
  DateTimeCreated is included when present and requested, or with
  `AllProperties`. An unknown folder returns `ErrorFolderNotFound`.
- Item class: a `[[public_item]]` has no class of its own and inherits
  its folder's - `IPF.<X>` becomes `IPM.<X>`, anything else `IPM.Note`.
  The wire element follows it: `t:CalendarItem` for `IPM.Appointment*`,
  `t:Contact` for `IPM.Contact*`, else `t:Message`.
- `GetItem` - hydrate item bodies by `ItemIds/ItemId`. Each requested
  id gets its own `GetItemResponseMessage`; an unknown id degrades that
  one message to `ErrorItemNotFound` (per-item, not batch-wide). The
  item element carries, in the `ItemType` / `MessageType` schema order,
  ItemId, ParentFolderId, ItemClass, Subject, `Body`, `Attachments`
  (metadata only, omitted when there are none), DateTimeReceived,
  Categories (omitted when empty), DateTimeCreated, `HasAttachments`, Flag
  (`FlagStatus` `Flagged` / `NotFlagged`). Only message elements carry
  ToRecipients, From and IsRead. Omitted fixture timestamps are absent
  from the response. The mail projection ignores `BaseShape`. A
  mail `GetItem` body that is not a strictly parsed SOAP request is
  read leniently for its `ItemId` values; one naming a typed item or
  a `RecurringMasterItemId` gets `ErrorInvalidRequest`. The body
  is `BodyType="HTML"` when the fixture item stages `body_html`, else
  `BodyType="Text"` from `body_text`.
- `GetAttachment` - attachment bytes by `AttachmentIds/AttachmentId`,
  base64 in `<t:Content>`. This is the other half of the hydration
  split: `GetItem` hands out metadata, `GetAttachment` hands out
  content. EWS addresses an attachment by id alone with no item
  context, so the loader enforces org-wide uniqueness of public
  attachment blob ids. An unknown id degrades that one message to
  `ErrorInvalidAttachmentId`.

### Public mail polling

Mail `FindItem` evaluates a `Restriction` over `item:DateTimeReceived`,
`item:DateTimeCreated`, and the integer extended property `0x0E23`.
The supported expressions are nonempty `And`, unary `Not`, `Exists`,
and `IsGreaterThanOrEqualTo` against a constant. Timestamp bounds are
compared as instants. A missing field fails `Exists` and compares
false.

One ascending `SortOrder` key may name any of the same three fields.
Missing keys sort last. Equal keys and requests without a sort keep
fixture order. `IndexedPageItemView` accepts `BasePoint="Beginning"`,
an offset, and a positive `MaxEntriesReturned`. Filtering and sorting
precede slicing. `TotalItemsInView` counts all matching rows, and
`IndexedPagingOffset` is the next offset on a non-final page.
Malformed or unsupported restrictions and sort keys return
`ErrorInvalidRequest`, as do invalid indexed page parameters.

When `AdditionalProperties` requests `0x0E23` with
`PropertyType="Integer"`, numbered rows carry it as a direct
`ExtendedProperty` of the item. Only staged article numbers are
emitted. Unsupported additional properties are ignored.

### Public calendar and contact reads

The public PIM read paths support `IPF.Appointment` and `IPF.Contact`
folders and their subclasses. Writes to typed public items are refused.

- Calendar range reads use `FindItem` with `CalendarView`. The mock
  collects singles and fixture-staged occurrences and exceptions whose
  effective intervals overlap the half-open window. A zero-duration
  event matches when its start falls inside the window. `StartDate`
  must precede `EndDate`, the folder must be a public calendar and no
  `Restriction` is allowed. Rows sort by
  effective start, then id. The response caps the rows at the requested
  limit and reports truncation through `IncludesLastItemInRange`.
  Recurring masters appear only in stored-item reads. Hydration can
  return the master rule. The fixture determines which instances exist.
- Calendar search and contact list/search use `IndexedPageItemView`
  with `BasePoint="Beginning"`, an offset, and a positive
  `MaxEntriesReturned`. The mock filters before slicing in declaration
  order, reports the filtered count, and supplies an advancing
  `IndexedPagingOffset` on non-final pages. Calendar search sees singles
  and masters. Contact list and search include distribution-list rows.
- The supported typed-item restriction is substring `Contains` with
  `IgnoreCase`, alone or under a single `Or`. Calendar search matches
  subject, location and plain body. Contact search matches display name,
  given name, surname, notes (`item:Body`) and the requested indexed email field
  (`EmailAddress1` through `EmailAddress3`). `CalendarView` takes a
  window and cap.
- `IdOnly` includes `ItemId` and the requested additional fields.
  Supported fields include item class, calendar item kind, contact names,
  company, job title and keyed email, phone and address dictionaries.
  Email entries preserve the staged `RoutingType`.
- `GetItem` returns one message per selector in request order, including
  missing ids. `ItemId` hydrates a stored item or staged instance.
  `RecurringMasterItemId OccurrenceId="..."` resolves an instance to its
  same-folder master. Typed hydration serves the requested calendar or
  contact fields, including plain-text body or notes. Calendar times and
  `OriginalStart` are instants and the item reports its named zone.

Typed rows require the corresponding folder class and have stable
ChangeKeys. `FindFolder` and `GetFolder` count singles, masters and
contact rows in `TotalCount`. The legacy mail-shaped `[[public_item]]`
remains available for existing fixtures that use a non-mail folder
class to exercise the mail path.

### Folder class

`[[public_folder]] folder_class` (default `IPF.Note`) is emitted as
`t:FolderClass`.

### Effective rights

`[[public_folder]] effective_rights` drives the `t:EffectiveRights`
block (CreateAssociated / CreateContents / CreateHierarchy / Delete /
Modify / Read / ViewPrivateItems, in that schema order). Omitted, a
folder is read-only (`Read` alone) - what an org-wide public folder
grants an ordinary user. `fixtures/shared-rights.toml` stages a
read-only and a writable public folder in the same fixture.

`FindFolder` and `GetFolder` expose folder metadata and rights even
when `Read` is false. `FindItem` requires `Read` on the requested
folder before selecting the mail, calendar, or contact projection.
`GetItem` requires `Read` on the folder of each resolved item or
recurring occurrence. `GetAttachment` checks the owning item's
current folder, including after a move that retains the attachment id.
A refusal returns `ErrorAccessDenied`, per selector for `GetItem` and
per attachment id for `GetAttachment`.

Writes enforce their own rights: `Modify` for
`UpdateItem`, `Delete` for `DeleteItem`, `Delete` on the source plus
`CreateContents` on the destination for `MoveItem`.
`fixtures/ews-public-writes.toml` stages one folder per rights shape.

`ChangeKey` is per resource. An item's is `CK-<FNV-1a of its id>-<its
write revision>`: the id part keeps keys distinct across items, the
revision advances on every effective write and never goes back, so an
A to B to A edit still yields a new key (a content hash would revive
the old one and let a stale `NeverOverwrite` through). A folder's is an
FNV-1a hash of its own fixture properties (folders are not writable).
A key changes only when its own resource does. The synthetic
`publicfoldersroot` reports `ChangeKey="CK-root"`.

### Writes (UpdateItem / DeleteItem / MoveItem)

Each requested item gets its own response message in request order.
A refusal affects only that item. Error messages carry no item identity.

- The mock's public write scope is mail projected as an `IPM.Note`
  class. Writes against public calendar and contact items return
  `ErrorInvalidOperation`.
- `UpdateItem` supports
  `SetItemField` on `message:IsRead` (a `t:Message` carrying `IsRead`), `item:Flag` (a
  `t:Item` carrying one `Flag/FlagStatus` of `Flagged` /
  `NotFlagged`), `item:Categories` (a `t:Item` carrying
  `Categories/String`s, text kept untrimmed), and `DeleteItemField` on
  `item:Categories`. Any other field or action, or a malformed value,
  refuses that whole `ItemChange` with `ErrorInvalidPropertySet` before
  any field applies. `ConflictResolution="NeverOverwrite"` requires a
  nonblank `ChangeKey` (`ErrorChangeKeyRequiredForWriteOperations` if
  absent or blank). A stale key returns `ErrorIrresolvableConflict`.
  The check and update share one write guard. `AlwaysOverwrite`
  accepts an update without a key.
  Success echoes `Items` with the item element and the same id plus
  its current key; a write that changes nothing keeps the key.
- `DeleteItem` retires the item for every `DeleteType`. Deletion is
  permanent. Replies omit `Items`. An absent id returns
  `ErrorItemNotFound`.
- `MoveItem` mints the moved item a new id, as Exchange does: a
  `pubitem-N` no item has held this run (authored ids included), with
  the source entry retired. `ReturnNewItemIds` set to `true` or `1`
  returns the new id in `Items`. An omitted or false value yields
  an empty `Items`. A move into the item's own folder is a no-op
  success that keeps the id. A public destination's projected
  item class must equal the source's (`ErrorMoveCopyFailed` otherwise -
  the mock derives class from the folder, so anything else would
  re-class the item). A destination that is neither a public folder nor
  a mailbox handle is `ErrorFolderNotFound`. Every check finishes before
  anything changes. A move may cross into or out of a mailbox: see
  "MoveItem across a mailbox" below.
- Rights denials return `ErrorAccessDenied`.

A retired item (deleted, or a move's source) stays in
the public item table with its payload dropped, so its id stays
reserved for the run. Every read path skips it, and an attachment id whose
last live owner is retired answers `ErrorInvalidAttachmentId`.
`IsRead` is one bit shared by every caller; real Exchange can keep
per-user read state on a public folder, which the mock does not model.

Writes land under the fixture write guard with no change-log
transition: public items belong to no account, so no account state
token, delta walk or push channel covers them. Push scope admission
excludes public folders in both Graph webhook and EWS streaming modes.
`POST /test/fixture/reset` rewinds writes, retirements and minted ids.

### MoveItem across a mailbox

`MoveItem` accepts a public folder and a mailbox folder as opposite
ends of a move. Graph `translateExchangeIds` resolves mailbox handles
(see [Graph](graph.md)). The base handle is `ews.` plus the lowercase
hex of the REST id.
A mailbox message that has moved carries a decimal move count suffix
(see "Streaming notifications" below). A mailbox `ItemId` must be the
message's current handle. An earlier handle returns `ErrorItemNotFound`.
A mailbox `FolderId` accepts only the base handle, even when a message
shares the folder's REST id. Public-folder and public-item ids may
never start `ews.`, so a handle is never ambiguous with the public tree.

- Mailbox message into a public folder: the destination needs
  `CreateContents` and a mail class. The message becomes a fresh public
  item (`pubitem-N`) that CARRIES the whole message (Cc, Message-ID,
  raw MIME, headers), with its projection filled from it: `IsRead` from
  `$seen`, `Flag` from `$flagged`, `Categories` from the keywords not
  starting `$`. Attachment ids are re-minted `pubitem-N.<blob>` (made
  unique), because `GetAttachment` resolves a public attachment id
  across the whole tree. The mailbox copy is destroyed as a mailbox-side
  transition: UIDs retired in every mailbox it sat in, `email_destroyed`
  routed to its account, so Graph / JMAP / IMAP / Gmail all see it go.
- Public item into a mailbox folder: the source folder needs `Delete`.
  The item becomes a fresh `mock-email-N` in the destination's account
  and mailbox, returned under `ReturnNewItemIds` as its `ews.` handle.
  The mock restores the carried message when present. Otherwise it
  builds a message from the projection (subject, sender, To,
  bodies, attachments re-minted `mock-email-N.<blob>`). Carried
  attachments retain their original mailbox blob ids. Those ids stay
  reserved against generated blob ids while the item is in the public
  tree. If a carried attachment conflicts with a live or reserved
  generated id, the restore returns `ErrorInvalidOperation` and leaves
  the item in place. Its mailbox placement
  is the destination's: keywords rebuilt as `$seen` iff `IsRead`,
  `$flagged` iff `Flag`, plus the categories - every other keyword of a
  carried message (`$draft`, `$deleted`, ...) belonged to its former
  placement and is dropped - a thread resolved in the destination
  account, no owner reaction, no upload association. A category
  starting `$` would land in the keyword namespace as a system flag, so
  that item is refused `ErrorInvalidOperation` rather than folded or
  stripped. The public item retires (its id stays reserved, its payload
  - the carried message included - is dropped). `email_created` is
  recorded for the destination account.
- No mailbox-side rights are checked: the mock models EWS rights on the
  public tree only.

## Autodiscover redirects

`[[autodiscover_redirect]]` fixture rows (`docs/fixture-format.md`)
stage address or URL redirects.

Every Autodiscover request goes through one handler on
`/autodiscover/...` and `/Autodiscover/...`. It serves the four
canonical paths plus every relative path a row names as `endpoint` or
`redirect_url`; anything else is a bare 404. The dialect comes from the
body - a `GetUserSettingsRequestMessage` is SOAP, an `Autodiscover`
root is POX - since a redirect URL need not end in `.svc` / `.xml`; a
body that selects neither falls back to the path (`.xml` -> the POX 400
`600` document, anything else a SOAP fault).

At a served path, a row whose `mailbox` matches the asked address
(case-insensitively) answers a redirect; a row with an `endpoint`
matches only there and beats a row without one, which matches only the
canonical paths. Otherwise the path answers ordinary settings built from
the serving mount, so a redirect target terminates a chain. Redirect
shapes:

- SOAP: a response-level `NoError` with the redirect at the user level:
  `<a:ErrorCode>RedirectAddress</a:ErrorCode>` or `RedirectUrl`, with
  `<a:RedirectTarget>`.
- POX: `<Account><Action>redirectAddr</Action><RedirectAddr>` or
  `<Action>redirectUrl</Action><RedirectUrl>`.

A path-relative `redirect_url` is emitted prefixed with the serving
mount's base URL. An absolute URL is emitted verbatim and its target
is not mounted. The loader restricts relative paths to `/autodiscover/`
plus unreserved ASCII segments. Redirect loops are served as authored.

## Streaming notifications (wired to PushHub)

Streaming subscriptions use the shared push hub and the same
account transitions as the JMAP, Gmail and Graph push surfaces.

- `Subscribe` registers the bearer-resolved account's mailbox folders and
  event types and returns a minted `SubscriptionId`. Explicit folders use
  the handles returned by Graph `translateExchangeIds` or distinguished
  names backed by fixture mailbox roles (including `inbox`, `sentitems`,
  `deleteditems`, and `junkemail`). The distinguished name `msgfolderroot`
  selects the account's synthetic mailbox root. The root's event handle is
  `ews.<lowercase hex of account id>.root` and is also accepted as an explicit
  `FolderId` for that account. Graph translation covers fixture records.
  Unknown, public and foreign folders return `ErrorFolderNotFound`, as
  does a request naming no folder without `SubscribeToAllFolders`.
  `SubscribeToAllFolders="true"` covers the account's mailbox folders.
  A request with no `EventType` returns `ErrorInvalidArgument`.
- `GetStreamingEvents` validates every requested id before draining queues.
  Repeated ids count once at their first occurrence. A successful poll
  emits `ResponseCode`, `Notifications` (one `t:Notification` per subscription
  with queued events, in request order), then `ConnectionStatus=OK`. An
  empty queue produces an empty `Notifications` heartbeat. A failing poll
  leaves every queue intact and returns `ErrorSubscriptionIds` in request
  order, followed by `ConnectionStatus=Closed`. Unknown ids and empty
  collections give `ErrorInvalidSubscription`. Empty ids fail the poll
  without being echoed. Under bearer enforcement, foreign subscriptions
  fail with `ErrorSubscriptionAccessDenied`, which takes precedence if
  the same poll also contains an invalid id.
- `Unsubscribe` removes the subscription and its queue. With bearer
  enforcement it also returns `ErrorSubscriptionAccessDenied` for another
  account's subscription. With enforcement off, poll and unsubscribe
  accept a subscription id from any account.

Committed account transitions stage item events from the mailbox
memberships at the two ends of each transition. Each event carries a
watermark derived from the account state and event ordinal, a UTC timestamp
at the mock epoch (2026-01-01) plus the account's transition count in seconds,
and the `ItemId` and `ParentFolderId` handles at that transition.
A newly delivered item adds `NewMailEvent` to its
`CreatedEvent` in each receiving folder other than Sent or Drafts, unless
the message carries the draft flag. A single-folder move within an account
produces `MovedEvent` with both folder ids. A move and flag change in the
same transition produce one move event. Other membership changes produce creates
and deletes per affected folder, and an item still in a folder produces a
modify event when the transition touches it.

As in [Exchange message moves](https://learn.microsoft.com/en-us/exchange/client-developer/exchange-web-services/how-to-move-and-copy-email-messages-by-using-ews-in-exchange),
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

Each poll returns a complete SOAP body and drains the queued events.
The response uses the
[MS-OXWSNTIF messages schema](https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-oxwsntif/8aa7c9c7-e3c3-4dd5-93d9-32b4a4981ce0).

## Out of scope

- `CreateItem`, `CreateFolder`, other folder writes, and
  `SyncFolderHierarchy` / `SyncFolderItems`.
- Pull and push subscriptions, and held-open `GetStreamingEvents` polls.
- DNS Autodiscover stages (SRV and CNAME).
- Mailbox-to-mailbox `MoveItem` (returns `ErrorInvalidOperation`).
- NTLM and Basic auth.
