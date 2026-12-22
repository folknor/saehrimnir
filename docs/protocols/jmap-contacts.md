# JMAP contacts

Use the [JMAP API](jmap.md) with `urn:ietf:params:jmap:contacts`.
An address book is a fixture contact folder. Each ContactCard is a
JSContact Card with an `addressBookIds` membership map.

For example, with `fixtures/jmap-contacts-model.toml`, send these calls
in `methodCalls` to read the address book and a card with labelled
addresses, a photo and organization details.

```json
[
  ["AddressBook/get", {"accountId":"account-1"}, "books"],
  ["ContactCard/get", {"accountId":"account-1","ids":["contact-full"]}, "cards"]
]
```

## AddressBook/get and ContactCard/get

The mock advertises `urn:ietf:params:jmap:contacts` when a fixture
has a `[[contact_folder]]`. Each account with a folder advertises `maxAddressBooksPerCard: 1`
and `mayCreateAddressBook: false`.

`AddressBook/get` returns `id`, `name`, `isDefault`, `sortOrder: 0`,
`isSubscribed: true`, null `description` and null `shareWith`.
`myRights` grants `mayRead` and `mayWrite` and denies `mayShare` and
`mayDelete`. Both get methods list all records for omitted or null
`ids`. Pass an array to get matching records and a `notFound` list.

`ContactCard/get` returns `@type: "Card"`, `version: "1.0"`,
`kind: "individual"`, `id` and `uid` (both the contact id),
`addressBookIds: { "<folder_id>": true }` and the stored fields below.
Empty maps are omitted.

| Fixture field | JSContact |
|---|---|
| `display_name` | `name: { @type: Name, full }` |
| `emails[i]` | `emails.e<i+1>: { @type: EmailAddress, address, <label>, pref? }` |
| `phones[i]` | `phones.p<i+1>: { @type: Phone, number, <label>, pref? }` |
| `organizations[i]` | `organizations.o<NNNN>: { @type: Organization, name }` (`""` for a title-only org) + `titles.t<NNNN>: { @type: Title, kind: title, name, organizationId: o<NNNN> }` when titled. NNNN is the 1-based index zero-padded to 4 |
| `addresses[i]` | `addresses.a<i+1>: { @type: Address, components, isOrdered: false, full?, <label>, pref? }`. Components are one `name` per street line, then `locality`, `region`, `postcode`, `country` |
| `notes` | `notes.n1: { @type: Note, note }` |
| `photo` | `media.p1: { @type: Media, kind: photo, uri }` (inline bytes are a base64 `data:` URI) |

For `<label>`, home gives `contexts: { private: true }` and work gives
`contexts: { work: true }`. Postal `billing` and `delivery` labels have
their own contexts. Phone kinds `mobile`, `voice`, `text`, `video`,
`main-number`, `textphone`, `fax` and `pager` use `features`.
Custom labels on emails and phones use free-text `label`.
The mock puts a custom postal label in one `contexts` key. It preserves
the exact spelling, including case, commas and empty strings. Bare
unregistered keys such as `summer` are a mock extension to RFC 9553's
registered or vendor-defined context values.

On write, a `private` context stores `home`. Every other single
context, a phone feature key, and a legacy `label` input store their
strings verbatim. A stored literal `private` and stored `home` both
appear as the `private` context. Echoing that context in an explicit
address write stores `home`.
`pref: 1` marks the stored primary (at most one per list).

## ContactCard/set

Create requires `addressBookIds` naming one existing book in the
request account. For example, this call adds a card to the sample book.

```json
["ContactCard/set", {
  "accountId": "account-1",
  "create": {
    "new": {
      "addressBookIds": {"cf-default": true},
      "name": {"full":"Ari"},
      "emails": {"e1":{"address":"ari@example.com","pref":1}}
    }
  }
}, "add"]
```

Guard a write with a string `ifInState` to get `stateMismatch` if the
account has changed. A wrong type for any [set argument](jmap.md#set-arguments)
gives `invalidArguments` before any card changes. With the
[`ignore_malformed_set_buckets` quirk](jmap.md#server-quirks), the server
skips a mistyped `create` or `update` and processes the remaining
operations. State guards and destroy lists still require valid types.

Updates affect the properties named in the patch. A supplied `null`
removes that property.
Omitted card data stays in its stored form, including the address labels
and inline photo media type. Organizations and titles share one stored
list. If the patch names just one, the other comes from the stored read
projection and the two are interpreted together. An organizations-only
patch must retain any keys referenced by the stored titles.

Replace a whole map such as `emails` when editing an entry. Map keys
derive from position and are read in numeric order (`e2` before `e10`).
A title without `organizationId` creates a title-only organization.
An empty organization name represents an absent name.

The following inputs give per-item `invalidProperties`.

- A `pref` other than 1 or two preferred entries in a list.
- Multiple context or feature keys or two label sources on one entry.
- A postal component kind outside the table above or a repeated
  scalar component.
- Unsupported organization fields such as `units`, a title kind other
  than `title`, a reference to an unknown organization or two titles
  on the same organization.
- Multiple notes, multiple photos, media other than photos or
  [invalid inline photo data](../fixture-format.md).
- A client-chosen `id` or `uid`, a different `@type`, `version` or
  `kind`, or unsupported properties such as `nicknames` and `onlineServices`.
- A nested path such as `emails/e1/pref`. Address book membership
  has separate rules below.

For writes to emails or the organizations and titles pair, hidden
fields survive when the identity matches. The server matches an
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

A successful create returns a `mock-contact-<n>` id. Writes are visible
in Graph and People. To move a card, replace `addressBookIds` with
`{"destination":true}` using the destination book's id, or remove the
old member and add the new one in the same patch. The result must name
exactly one existing address book in the request account, otherwise
the item fails with `invalidProperties`. Updating or destroying a card
in another account gives `notFound`.

## ContactCard/query

Use [JMAP query paging and sorting](jmap.md#queries). All keys in a
condition must match. Filters support `inAddressBook` (folder membership), `text`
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

Sort keys `created` and `updated` compare instants in the requested
direction. Missing dates sort last in either direction. Ties fall
through to the next key, then to ascending id, the default order.
Collation is ignored for dates. Other sort properties return
`unsupportedSort`, including `name/given`, `name/surname` and
`name/surname2`. People name parts and CardDAV's retained `N`
are protocol-specific. The anchor resolves against the filtered and
sorted result set. A missing anchor returns `anchorNotFound`.

## ContactCard/changes

Follow [account-wide changes](jmap.md#state-and-changes). A move
between books is one update. There is no address book filter for this
method. Unknown or evicted states return `cannotCalculateChanges`.

`AddressBook/set`, `AddressBook/changes`, `ContactCard/copy` and
`ContactCard/queryChanges` return `unknownMethod`.
