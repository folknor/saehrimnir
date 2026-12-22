# CardDAV

Point the client at `http://127.0.0.1:<CARDDAV>/` using the readiness
file's `CARDDAV` port (`--carddav-port`). Each
[contact folder](../fixture-format.md#contact-folders-and-contacts-optional)
is a personal address book. Its cards are shared with Graph, JMAP and
[People](people.md). The [directory](#directory-gateway) is a separate,
read-only search service. Send XML and vCards as UTF-8. A body
over 2 MiB returns 413.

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
| other | personal routes | Returns 405 with `Allow`. |

`{user}` is a fixture account id, `{book}` a contact folder id, and
`{contact}` a contact id. Generated resource hrefs percent-encode each
path segment before XML escaping. Incoming paths are decoded per
segment as UTF-8. Malformed escapes, invalid UTF-8 and empty segments
are refused. A collection path may end in one slash. A card path cannot.
Use the returned hrefs. A final `.vcf` is stripped once, so bare ids
work unless the id itself ends in `.vcf`. Books and cards resolve within
the named account.
Account, address book and card ids must be non-empty and cannot be `.` or `..`.

## Discovery flow

Use `D` for `DAV:`, `C` for `urn:ietf:params:xml:ns:carddav` and
`CS` for `http://calendarserver.org/ns/`. Request extension properties
such as `C:addressbook-home-set` and `CS:getctag` explicitly.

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

For example, send this PROPFIND body to the principal URL to discover
both the personal home and any directory. A 404 propstat for the
gateway can accompany a 200 propstat for the home.

```xml
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
  <D:prop><C:addressbook-home-set/><C:directory-gateway/></D:prop>
</D:propfind>
```

## Sync a personal address book

1. Use PROPFIND with `Depth: 1` on the book URL. The following body
   requests the book's CTag and each card's ETag in one round trip.

   ```xml
   <D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
     <D:prop><D:resourcetype/><CS:getctag/><D:getetag/></D:prop>
   </D:propfind>
   ```

2. In the 207, keep the collection row separate from card rows.
   Read each property's status. Cards have an empty `D:resourcetype`
   and no CTag. Compare hrefs and ETags with the previous complete
   listing. Missing hrefs indicate removals or moves.
3. GET each new or changed card, or use `addressbook-multiget`.
   GET returns `text/vcard; charset=utf-8` and an ETag. Save both the
   card validators and the book CTag after processing the changes.
4. On the next poll request `CS:getctag` at `Depth: 0`. If it changed,
   repeat the listing. There is no `sync-collection` support. A REPORT
   with an unknown root on a personal book returns 400.

## Fetch and search with REPORT

Send REPORT to the book URL. For example, to fetch two cards together
using the default response properties, substitute their actual hrefs.

```xml
<C:addressbook-multiget xmlns:C="urn:ietf:params:xml:ns:carddav" xmlns:D="DAV:">
  <D:href>/addressbooks/a1/friends/ada.vcf</D:href>
  <D:href>/addressbooks/a1/friends/grace.vcf</D:href>
</C:addressbook-multiget>
```

`REPORT addressbook-multiget` takes one or more direct `DAV:href` children.
The listener accepts path-absolute references and same-origin absolute
HTTP URIs within the requested book. It returns a 207 with one response
per href, echoing the trimmed request href. An empty href or one
containing an XML element returns 400 for the whole request. Foreign, malformed,
missing and out-of-book resources receive a per-resource 404, as do
hrefs with a query or fragment.

### Text search

This query asks for names starting with `Ada` and limits the result to
ten cards. The same body works on the directory gateway.

```xml
<C:addressbook-query xmlns:C="urn:ietf:params:xml:ns:carddav" xmlns:D="DAV:">
  <D:prop><D:getetag/><C:address-data/></D:prop>
  <C:filter>
    <C:prop-filter name="FN">
      <C:text-match match-type="starts-with">Ada</C:text-match>
    </C:prop-filter>
  </C:filter>
  <C:limit><C:nresults>10</C:nresults></C:limit>
</C:addressbook-query>
```

`addressbook-query` requires a CardDAV filter. An empty filter
matches the whole book. A nonempty filter combines its `prop-filter`
children with `anyof` (the default) or `allof`. The supported vCard
properties are FN, N, EMAIL, TEL, ADR, ORG, TITLE, NOTE, NICKNAME,
CATEGORIES, UID and URL.

- An empty `prop-filter` tests presence. A lone `C:is-not-defined`
  child tests absence.
- A `prop-filter` can combine several `text-match` children using its
  own `test="anyof"` (default) or `test="allof"`. They must succeed
  on a single occurrence. Two EMAIL lines cannot split an `allof` test.
- Matching decodes XML entities and vCard text escapes, and searches
  individual components or list entries. `match-type` defaults to
  `contains` and also accepts `equals`, `starts-with` and `ends-with`.
  `negate-condition="yes"` negates the match on that occurrence.
  A missing property still fails a negated text match.

The default `i;unicode-casemap`
uses RFC 5051 simple titlecase followed by compatibility decomposition
(NFKD). Text operations compare the resulting keys. `i;ascii-casemap` and
`i;octet` are also supported.

Query and multiget return `D:getetag` and the whole `C:address-data`
when the selector is omitted. Use `D:prop` to select from these and
`D:resourcetype` and `D:getcontenttype`. `D:allprop` alone omits the
vCard. `C:address-data` accepts `content-type="text/vcard"` and
`version="3.0"` and can contain an empty `C:allprop`.

Malformed requests return 400. Unsupported properties in a filter or
parameter tests return 403 `C:supported-filter`. Unsupported collations
and partial or unsupported card formats return 403 `C:supported-collation`
and `C:supported-address-data` respectively. A deliberately malformed
fixture card stays in the results even if its text cannot be searched.

Matches are ordered by contact id. `C:limit/C:nresults` keeps up to
the requested unsigned count. When more cards match, the 207
includes a response-level 507 for the request URI with
`DAV:number-of-matches-within-limits`. Check for that row even on HTTP 207.
There is no continuation token. Increase or remove the limit for a
complete result.

## Directory gateway

Request `C:directory-gateway` on the requesting account's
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
depth. Its `displayname` is `Directory` and its `supported-report-set`
advertises only `addressbook-query`. It accepts the same filters,
selectors and limit as a personal book. An unmodeled report gets 403
with `DAV:supported-report`. Other verbs on the collection return 405,
including OPTIONS. Request `C:address-data` in the query itself.
Individual result hrefs identify matches but GET returns 404. There
is no directory multiget.

Each row is a vCard 3.0 projection of a directory person with its
fixture id as UID and a content-derived ETag. An id such as
`people/a` has href `/directory/{user}/people%2Fa.vcf`. Directory
rows are immutable for the lifetime of the fixture and never enter
personal contact listings or writes.

## vCard projection

Personal GET and REPORT emit vCard 3.0 with CRLF line endings, folded
at 75 octets. UID is the contact id. FN holds the display name. N
holds the [structured name](#names) or the display name repeated in
the family-name slot. EMAIL, TEL, ORG, TITLE, ADR, NOTE and PHOTO
follow when present, then REV when known and any extra properties.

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
  digits or `+-.` use `PHOTO;ENCODING=b;TYPE=<SUBTYPE>:` (e.g. `JPEG`). Other
  inline photos use `PHOTO;VALUE=uri:` with a base64 `data:` URI preserving
  the stored media type. URI photos also use `PHOTO;VALUE=uri:`. PUT reads both
  forms. Inline media types are stored lowercase and must be a
  `type/subtype` token without parameters. A bare binary hint is read
  as an `image/` subtype. Invalid inline types or base64 are 400.
  Without a hint the mock detects the image type from the bytes and
  falls back to `application/octet-stream`. Inline is `ENCODING=b` /
  `base64` or `VALUE=binary`, with at most one media-type hint (`TYPE`
  or `MEDIATYPE`). PUT returns 400 for any other encoding or value
  type, two hints even when they agree, or a hint on a URI photo.
  The shared contact stores one picture. A second non-empty PHOTO
  returns 400, including when one PHOTO is inline and the other is a URL.

A PUT replaces the whole card. Omitting PHOTO or an extra property
clears it. The mock accepts folded lines, escaped `\,` `\;` `\n` `\\`,
quoted parameter values and `itemN.` group prefixes.

Contact groups and email display names (matched by address) survive
updates. If duplicate emails have different hidden names, or identical
structured addresses have different formatted text, writing that entry
is ambiguous and returns 400. The merged contact must have at most
one primary per list.

Set `malformed_vcard = true` on a fixture contact to serve a card
with an unterminated quoted EMAIL parameter. A successful PUT replaces
it with a regular card.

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
echoing the N this server served for the old name.

### Revision dates

`REV` carries the shared contact modification instant. PUT accepts a
single ungrouped `REV` with a complete date-time and explicit offset.
Both the extended vCard 3.0 and basic vCard 4.0 forms are understood.
A date-only or floating revision and the vCard 4.0 `CREATED` property
are refused with 400. Both forms allow fractional seconds. If present, the
single `VALUE` parameter must be `date-time` for 3.0 or `timestamp` for 4.0.
The served vCard 3.0 writes a known revision as an extended UTC date-time.

A content edit with an omitted or echoed revision clears it. A PUT
with no content change retains the previous revision when it omits
`REV`. MOVE keeps the date because it changes only the address book.
Edits made through another protocol use the same shared revision
rule. Creation metadata is carried through PUT and MOVE.

### Properties the model has no slot for

PUT can preserve extra vCard 3.0 properties such as `BDAY`, `URL`,
`NICKNAME` and `X-` extensions.

- These lines appear after the shared properties, unfolded and otherwise
  verbatim except for group names. Graph, People and JMAP preserve them
  without exposing them. MOVE keeps them and the next PUT replaces them.
- A group containing only extra properties (such as Apple's `item1.URL`
  and `item1.X-ABLabel`) stays together under a fresh `itemK` group name
  after the ORG / TITLE groups.
- An Apple `X-ABLabel` grouped with exactly one EMAIL, TEL or ADR is
  that entry's label: `_$!<Work>!$_` unwraps to `work`, lowercased like
  a TYPE label, and is served as TYPE (no sidecar). It must agree with
  any TYPE label on the entry, the entry must carry a value, and the
  label must read back unchanged (non-empty, no surrounding space, no
  `,` or `"`, not `pref` / `internet`); otherwise 400.

### Invalid cards

The following return 400.

- A group mixing extra and shared properties outside the `X-ABLabel`
  case above.
- Extra properties in vCard 4.0. A 4.0 card with only supported
  properties is accepted after decoding RFC 6868 parameter escapes.
- Unsupported parameters. EMAIL, TEL and ADR allow TYPE and PREF.
  PHOTO allows ENCODING, TYPE, VALUE and MEDIATYPE. REV allows VALUE.
  Other shared properties accept none. TYPE labels cannot contain
  a double quote or a control character.
- Two differing values for UID, FN, N or NOTE.
- Anything other than one `BEGIN:VCARD` through `END:VCARD` card,
  repeated VERSION or a version other than 3.0 or 4.0. Omitting
  VERSION selects 3.0.
- Characters XML 1.0 cannot carry in a multiget, including control
  characters other than tab, CR and LF, and U+FFFE or U+FFFF.

## Mutations

For example, PUT this body to `/addressbooks/a1/friends/ada.vcf` with
`If-None-Match: *` to create a card in the existing `friends` book.
The URL supplies the id if you omit UID.

```text
BEGIN:VCARD
VERSION:3.0
UID:ada
FN:Ada Lovelace
N:Lovelace;Ada;;;
EMAIL;TYPE=work,PREF:ada@example.test
END:VCARD
```

PUT returns 201 on create or 204 on update. It carries the resulting
strong ETag only when a GET would return exactly the bytes sent.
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

After MOVE, both books have new CTags. The old href disappears
and the new one appears. Account-wide People sync sees an update.

## Request log

A contact PUT with nonempty UTF-8 text records the vCard as a JSON string
in an additional row, subject to the [request-log cap](../request-log.md#carddav).

## ETags and CTags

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
[OAuth](oauth.md)). The URL principal determines the
scope of resource lookups.

## Out of scope

Collection creation and mutation, COPY, sync-collection and PROPPATCH.
