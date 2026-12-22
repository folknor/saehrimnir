# Ratatoskr's CardDAV client surface

The CardDAV listener projects the shared `[[contact_folder]]` and
`[[contact]]` fixture records and the account directory, so a write
through CardDAV is visible through Graph, JMAP and People and the
reverse. Start it with `--carddav-port` and read the bound port from the
`CARDDAV` readiness line.

## Wire shape at a glance

| Verb | Path | Purpose |
|---|---|---|
| `OPTIONS` | personal DAV routes | Returns `DAV: 1, 3, addressbook` and `Allow`. |
| `PROPFIND` | `/` or `/.well-known/carddav` | Discover the current principal. |
| `PROPFIND` | `/principals/{user}/` | Discover `addressbook-home-set`. |
| `PROPFIND` | `/addressbooks/{user}/` | List address books with Depth 1. |
| `PROPFIND` | `/addressbooks/{user}/{book}/` | Read the book's properties with Depth 0, or also list cards with Depth 1. |
| `PROPFIND` | `/addressbooks/{user}/{book}/{contact}.vcf` | Read card properties. |
| `REPORT` | `/addressbooks/{user}/{book}/` | Fetch cards by href or query by text. |
| `PROPFIND`, `REPORT` | `/directory/{user}/` | Discover gateway properties or query the account directory. |
| `GET` | card URL | Read vCard and ETag. |
| `PUT` | card URL | Create or replace a card. |
| `DELETE` | card URL | Remove a card. |
| `MOVE` | card URL | Move a card to another book under the same principal. |
| other | any | Returns 405 with `Allow`. |

`{user}` is a fixture account id, `{book}` a contact folder id, and
`{contact}` a contact id. Generated resource hrefs percent-encode each
path segment before XML escaping. Incoming paths are decoded per
segment as UTF-8. Malformed escapes, invalid UTF-8 and empty segments
are refused. A collection path may end in one slash. The listener emits card hrefs with the `.vcf` suffix and accepts
paths with or without it. Books and cards resolve within the named account.
Account, address book and card ids must be non-empty and cannot be `.` or `..`.

## Discovery flow

PROPFIND selects namespace-qualified properties directly under
`DAV:prop`. A malformed body or conflicting selector returns 400.
An empty body and `DAV:allprop` return the resource's available base DAV
properties. `DAV:include` can add properties to allprop, and
`DAV:propname` returns all available property names without values.
Explicitly requested unavailable properties appear in a 404 propstat.
Depth defaults to 0, and the mock lists at most one level of members.

1. PROPFIND on `/` or `/.well-known/carddav` returns 207 with the
   requested `current-user-principal` or `principal-URL` pointing to
   `/principals/{user}/`. A recognized bearer token or a Basic username
   matching an account id selects that principal. Otherwise discovery uses
   the primary account.
2. PROPFIND on that principal returns the requested
   `addressbook-home-set` pointing to `/addressbooks/{user}/`.
   The requested `displayname` is the URL principal's account name.
   The CardDAV XML namespace is `urn:ietf:params:xml:ns:carddav`.
3. PROPFIND on the home with Depth 1 returns the home and its books.
   Each book can expose `resourcetype` (collection and addressbook),
   `displayname`, and `getctag` in the CalendarServer namespace.
   Depth 0 returns only the home.

## Card listing and fetch

A Depth 1 PROPFIND on an address book returns the book and its
cards. Cards expose `getetag` and `getcontenttype` when requested.
A Depth 0 PROPFIND on the book can check its CTag before listing.

`REPORT addressbook-multiget` takes one or more direct `DAV:href` children.
The listener accepts path-absolute references and same-origin absolute
HTTP URIs within the requested book. It returns a 207 with one response
per href, echoing the request href. Foreign, malformed, missing and
out-of-book resources receive a per-resource 404. Hrefs carrying a query
or fragment also receive a per-resource 404.

`REPORT addressbook-query` requires a CardDAV filter. An empty filter
matches the whole book. A nonempty filter combines its `prop-filter`
children with `anyof` (the default) or `allof`. The supported vCard
properties are FN, N, EMAIL, TEL, ADR, ORG, TITLE, NOTE, NICKNAME,
CATEGORIES, UID and URL. Filters check for presence, absence, or one
or more `text-match` conditions on an occurrence of the named
property. Text matching decodes XML entities and vCard text escapes,
and searches individual structured components or list entries where
applicable. It supports `contains`, `equals`, `starts-with` and
`ends-with`, with optional negation. The default `i;unicode-casemap`
uses RFC 5051 simple titlecase followed by compatibility decomposition
(NFKD). Text operations compare the resulting keys. `i;ascii-casemap` and
`i;octet` are also supported.

Query and multiget results use the same DAV property selection. The text
search requests `DAV:resourcetype` and `DAV:getetag`; requesting
`C:address-data` includes the entire vCard. Omitting the selector
returns the ETag and full card. Malformed query bodies return 400.
Unsupported filter properties or parameter tests, collations, and
address-data projections return 403 with the corresponding CardDAV
precondition. A deliberately malformed fixture card remains a
candidate so hydration can report its failed id.

Matches are ordered by contact id. `C:limit/C:nresults` keeps up to
the requested unsigned count. When more cards match, the 207
includes a response-level 507 for the request URI with
`DAV:number-of-matches-within-limits`. Ordinary books accept the
directory query's any-of filter over FN, EMAIL, N and NICKNAME.

## Directory gateway

Request `CARDDAV:directory-gateway` on the requesting account's
principal. It returns one href, `/directory/{user}/`, when the account
has directory access. `[[account]] directory = true` can stage an empty
directory. With the field omitted, having any `[[directory_person]]` rows
grants access. Without access the property returns a 404 propstat.
Only the account selected by the listener's discovery rules can use its
gateway. Requests to another account's gateway or one without access
return 404.

The gateway sits outside the address book home. Its PROPFIND
`resourcetype` includes DAV collection, CardDAV address book and the
CardDAV directory marker. PROPFIND lists just the collection at any
depth. The gateway accepts `addressbook-query` with the same filters,
selectors and limit as a personal book. An unmodeled report gets 403
with `DAV:supported-report`. Other verbs on the collection return 405,
and individual result hrefs are available only as query identities.

Each row is a vCard 3.0 projection of a directory person with its
fixture id as UID and a content-derived ETag. An id such as
`people/a` has href `/directory/{user}/people%2Fa.vcf`. Directory
rows are immutable for the lifetime of the fixture and never enter
personal contact listings or writes.

GET returns the vCard with `Content-Type: text/vcard; charset=utf-8`
and an ETag.

## vCard projection

GET and REPORT emit vCard 3.0 with CRLF line endings, folded at 75
octets. The server serializes the shared contact into its canonical
vCard representation. UID is the contact id. FN holds
the display name; N is the stored structured name (below) while it
still belongs to that display name, else the display name repeated in
the family-name slot. The projection emits EMAIL, TEL, ORG, TITLE,
ADR, NOTE and PHOTO when present, then the stored residue.

- EMAIL / TEL / ADR: the stored label (TEL: the kind) as TYPE values
  and `PREF` for the stored primary, comma-joined in one TYPE
  parameter (`EMAIL;TYPE=work,PREF:`). On PUT, `PREF` (any case) as a
  TYPE value or a `PREF=1` parameter is the preference; `INTERNET` is
  dropped; the remaining TYPE values, lowercased and comma-joined, are
  the label. A `PREF` rank other than 1 is 400 (the model keeps a
  boolean, not a rank), and so is more than one preferred entry in one
  list.
- ORG / TITLE: one organization is a plain `ORG:name;department`
  (`;department` omitted when none) plus `TITLE:`; a title-only
  organization emits only TITLE. Several organizations are emitted as
  adjacent `itemN.ORG` / `itemN.TITLE` pairs, N from 1. On PUT a
  grouped TITLE pairs with the ORG of its group; an ungrouped TITLE
  pairs with the ungrouped ORG before it when that ORG has no title
  yet; any other TITLE (including a `standalone.TITLE` the client writes) is a
  title-only organization. An ORG with more than two components is
  400. The ORG unit component is the department, so it round-trips.
- ADR: `ADR;TYPE=<label>[,PREF]:;;street;locality;region;postal;country`,
  street lines newline-joined in the model and `\n`-escaped on the
  wire. A non-empty post-office box or extended component on PUT is
  400. An address holding only formatted text has no ADR form: it is
  not served, and a PUT keeps it (appended after the parsed addresses,
  in stored order). A parsed address takes the stored `formatted` text
  of the stored address with the same structured components, else
  none.
- PHOTO: inline `image/` types with a subtype made of ASCII letters,
  digits or `+-.` use `PHOTO;ENCODING=b;TYPE=<SUBTYPE>:` (e.g. `JPEG`). Other inline photos
  use `PHOTO;VALUE=uri:` with a base64 `data:` URI preserving the stored
  media type. URI photos also use `PHOTO;VALUE=uri:`. PUT reads both
  forms. Inline media types are stored lowercase and must be a
  `type/subtype` token without parameters. A bare binary hint is read
  as an `image/` subtype. Invalid inline types or base64 are 400.
  Inline binary with no hint takes the sniffed image type or `application/octet-stream`
  if the bytes are unrecognized. Inline is `ENCODING=b` /
  `base64` or `VALUE=binary`, with at most one media-type hint (`TYPE`
  or `MEDIATYPE`). PUT returns 400 for any other encoding or value
  type, two hints even when they agree, or a hint on a URI photo.
  The shared contact stores one picture. A second non-empty PHOTO
  returns 400, including when one PHOTO is inline and the other is a URL.

A PUT is a full representation: a property the card omits is
cleared, PHOTO and residue included. It accepts folded lines, escaped
`\,` `\;` `\n` `\\`, quoted parameter values and `itemN.` group
prefixes. What vCard cannot carry is preserved on update: email
display names (by address) and groups. The merged contact must hold at
most one primary per list, else 400. Setting `malformed_vcard = true`
serves a card with an unterminated quoted EMAIL parameter to exercise
the client's `failed_ids` path. Hydration records the fetched href
when the card fails to parse.

### Names

An explicit empty `FN:` clears the display name, including when a client
echoes the old N in a clear request. A card without FN gets its display
name by joining the non-empty N components in this order, with spaces
between them: prefix, given, additional, family, suffix. A non-empty N that is
not the derived form (the display name in the family slot) is stored
verbatim, bound to the display name the card produced, and served in
place of the derived N while the contact carries that name. A rename
through any protocol therefore stops it being served; it serves again
if the name returns, since it is retained source data for that name. A
cleared name binds no N, and neither does a PUT that changes FN while
echoing the N this server served for the old name (the client's rename
keeps every line it did not edit).

### Revision dates

`REV` carries the shared contact modification instant. PUT accepts a
single ungrouped `REV` with a complete date-time and explicit offset.
Both the extended vCard 3.0 and basic vCard 4.0 forms are understood.
A date-only or floating revision and the vCard 4.0 `CREATED` property
are refused with 400. The mock accepts fractional seconds in either form. The served vCard
3.0 writes a known revision as an extended UTC date-time.

A content edit with an omitted or echoed revision clears it. A PUT
with no content change retains the previous revision when it omits
`REV`. MOVE keeps the date because it changes only the address book.
Edits made through another protocol use the same shared revision
rule. Creation metadata is carried through PUT and MOVE.

### Properties the model has no slot for

The model stores UID, FN, N, EMAIL, TEL, ORG, TITLE, ADR, NOTE, PHOTO
and REV. Every other property a PUT carries (`BDAY`, `URL`, `NICKNAME`,
`X-...`) is stored or refused, never dropped:

- Stored as CardDAV-only residue, each unfolded
  line verbatim, and re-emitted after the modelled lines on every
  read. Graph, People and JMAP cannot see it and carry it through
  their writes; CardDAV MOVE keeps it; the next PUT replaces it. The client
  relies on this: its update re-sends the card it read with every
  property it does not model untouched.
- A group of only residue lines (Apple's `item1.URL` +
  `item1.X-ABLabel`) stays together, re-emitted under a fresh `itemK`
  numbered past the groups the ORG / TITLE pairing uses.
- An Apple `X-ABLabel` grouped with exactly one EMAIL, TEL or ADR is
  that entry's label: `_$!<Work>!$_` unwraps to `work`, lowercased like
  a TYPE label, and is served as TYPE (no sidecar). It must agree with
  any TYPE label on the entry, the entry must carry a value, and the
  label must read back unchanged (non-empty, no surrounding space, no
  `,` or `"`, not `pref` / `internet`); otherwise 400.

Refused with 400, since the stored contact could not keep the meaning:

- a residue line grouped with a modelled property (other than the
  `X-ABLabel` case), whose binding a regrouped re-emission would lose;
- a residue line in a vCard 4.0 card (the mock serves 3.0 and cannot
  carry 4.0 semantics); a 4.0 card of modelled properties is accepted,
  its RFC 6868 parameter escapes decoded first;
- a parameter on a modelled property outside its slot (EMAIL / TEL /
  ADR: TYPE, PREF; PHOTO: ENCODING, TYPE, VALUE, MEDIATYPE; the rest:
  none), and a TYPE label carrying `"` or a control character;
- two differing values for UID, FN, N or NOTE;
- anything but exactly one `BEGIN:VCARD` ... `END:VCARD` card, a
  second VERSION, or a VERSION other than 3.0 / 4.0 (none reads as
  3.0);
- a character XML 1.0 cannot carry (control characters other than tab,
  CR and LF; U+FFFE; U+FFFF), since a multiget embeds the card.

## Mutations

PUT returns 201 on create or 204 on update. It carries the resulting
strong ETag only when the card the mock now serves is byte for byte
the request body (RFC 6352 section 6.3.2.3: a strong ETag on a PUT
response promises a GET returns the octets sent). Otherwise there is
no ETag header. The client accepts a successful PUT without an ETag.
GET, PROPFIND and REPORT expose the current validator. A supplied UID
that differs from the URL id returns 400.
A live id at another resource returns 409 before evaluating
preconditions. The fixture stores one live contact per id.

PUT supports create-only `If-None-Match: *`. PUT, DELETE, and MOVE
check `If-Match` on the current card using strong ETag comparison
(RFC 9110 section 13.1.1). The bare wildcard `*` matches any existing
card. A quoted `"*"` is an ordinary tag. Tag lists require quoted tags,
and weak tags never match. Multiple field lines are combined into one
list. A field line with bytes outside visible ASCII fails the entire
precondition. A failed comparison returns 412.
PUT with `If-Match` also returns 412 if the card is absent. DELETE
returns 204 on success or 404 for a missing card.

MOVE accepts a path-absolute or same-origin HTTP URL in
`Destination`. Missing or malformed destinations return 400 and
a different origin returns 502. The source card must exist.
The destination must keep the same principal and contact id and
name another address book. An invalid destination resource returns
403 and an absent destination book returns 409. Success returns
201 with the new ETag and Location. The listener ignores
`Overwrite` because the fixture cannot hold two cards with one id.

Every write is recorded in the fixture change log. MOVE records one account-wide
update, a removal from the source book, and a creation in the
destination book.

## Request log

A contact PUT with nonempty UTF-8 text records the vCard as a JSON string
in an additional row, subject to the [request-log cap](../request-log.md#carddav).

## ETag / CTag derivation

A card's ETag moves whenever that card is written through any protocol.
A book's CTag moves on the book's own lifecycle and on every contact
placed in it at either end of a write, moves in or out included. Neither
tag returns to an earlier value: not after change-log eviction and not
across `POST /test/fixture/reset`. Treat both as opaque equality tokens.

## Authentication

The listener accepts any credentials by default, including requests
without credentials. With `[oauth] enforce = true`, it requires a
valid bearer token and otherwise answers with an empty body and the
status and `WWW-Authenticate` challenge of the refusal class (see
`docs/protocols/oauth.md`). The URL principal determines the
scope of resource lookups.

## Out of scope

Collection creation and mutation, COPY, sync-collection and PROPPATCH.
