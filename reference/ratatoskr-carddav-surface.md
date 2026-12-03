# Ratatoskr's CardDAV client surface

The CardDAV listener (`src/carddav/`) projects the shared
`[[contact_folder]]` and `[[contact]]` fixture records. Start it with
`--carddav-port` and read the bound port from the `CARDDAV` readiness
line.

## Wire shape at a glance

| Verb | Path | Purpose |
|---|---|---|
| `OPTIONS` | any | Returns `DAV: 1, 3, addressbook` and `Allow`. |
| `PROPFIND` | `/` or `/.well-known/carddav` | Discover the current principal. |
| `PROPFIND` | `/principals/{user}/` | Discover `addressbook-home-set`. |
| `PROPFIND` | `/addressbooks/{user}/` | List address books with Depth 1. |
| `PROPFIND` | `/addressbooks/{user}/{book}/` | Read the book's properties with Depth 0, or also list cards with Depth 1. |
| `PROPFIND` | `/addressbooks/{user}/{book}/{contact}.vcf` | Read card properties. |
| `REPORT` | `/addressbooks/{user}/{book}/` | Fetch cards by href or query by text. |
| `GET` | card URL | Read vCard and ETag. |
| `PUT` | card URL | Create or replace a card. |
| `DELETE` | card URL | Remove a card. |
| `MOVE` | card URL | Move a card to another book under the same principal. |
| other | any | Returns 405 with `Allow`. |

`{user}` is a fixture account id, `{book}` a contact folder id, and
`{contact}` a contact id. Path segments are percent-decoded. The
listener emits card hrefs with the `.vcf` suffix and accepts paths
with or without it. Books and cards resolve within the named account.

## Discovery flow

1. PROPFIND on `/` or `/.well-known/carddav` returns 207 with the
   requested `current-user-principal` or `principal-URL` pointing to
   `/principals/{user}/`. A Basic username matching an account id
   selects that principal. Otherwise discovery uses the primary account.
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

`REPORT addressbook-multiget` takes a list of `href` elements.
The listener matches the path of each href within the requested
book and returns a 207 with one response per href. Each match
includes `getetag` and `address-data`. Missing or out-of-book
hrefs receive a per-resource 404.

`REPORT addressbook-query` accepts a single `prop-filter` with
a `text-match`. It matches case-insensitive substrings in FN or N
(display name), EMAIL, TEL, ORG (name or department), TITLE, ADR
(any structured component), or NOTE. Unsupported
properties match no cards. Without a usable text filter it returns
the whole book. Results carry the same properties as multiget.
Other REPORT bodies on an existing book return 400.

GET returns the vCard with `Content-Type: text/vcard; charset=utf-8`
and an ETag.

## vCard projection

GET and REPORT emit vCard 3.0 with CRLF line endings, folded at 75
octets. UID is the contact id. FN holds the display name and N
repeats it in the family-name slot. The projection emits EMAIL, TEL,
ORG, TITLE, ADR, NOTE and PHOTO when present.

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
  yet; any other TITLE (including bifrost's `standalone.TITLE`) is a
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
- PHOTO: inline bytes as `PHOTO;ENCODING=b;TYPE=<SUBTYPE>:` (e.g.
  `JPEG`), a URI as `PHOTO;VALUE=uri:`. PUT reads both, plus a `data:`
  URI value; base64 that does not decode is 400. An inline photo with
  no TYPE takes the sniffed image type.

A PUT is a full representation: a property the card omits is
cleared, PHOTO included. It accepts folded lines, escaped `\,` `\;`
`\n` `\\`, quoted parameter values and `itemN.` group prefixes. N
supplies the family-name fallback if FN is absent. What vCard cannot
carry is preserved on update: email display names (by address) and
groups. The merged contact must hold at most one primary per list,
else 400. Setting `malformed_vcard = true` serves a card with an
unterminated quoted EMAIL parameter to exercise the client's
`failed_ids` path.

## Mutations

PUT returns 201 on create or 204 on update, with the resulting
ETag. A supplied UID that differs from the URL id returns 400.
A live id at another resource returns 409 before evaluating
preconditions. The fixture stores one live contact per id.

PUT supports create-only `If-None-Match: *`. PUT, DELETE, and MOVE
check `If-Match` on the current card using strong ETag comparison
(RFC 9110 section 13.1.1). Weak validators never match. The wildcard
matches any existing card. A failed comparison returns 412.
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

Writes use the shared fixture change log. MOVE records one account-wide
update, a removal from the source book, and a creation in the
destination book.

## ETag / CTag derivation

An ETag derives from a durable per-record touch counter, plus the
fixture's reset epoch and the owning account. A CTag derives the same
way from a per-collection counter that moves on the book's own
lifecycle and on every contact placed in it at either end of a write,
moves in or out included. The counters are not read from the bounded
change log, so neither tag returns to an earlier value: not after the
transitions that touched the record are evicted, and not across
`POST /test/fixture/reset`. Treat both as opaque equality tokens.

## Authentication

The listener accepts any credentials by default, including requests
without credentials. With `[oauth] enforce = true`, it requires a
valid bearer token and otherwise answers with an empty body and the
status and `WWW-Authenticate` challenge of the refusal class (see
`reference/ratatoskr-oauth-surface.md`). The URL principal determines the
scope of resource lookups.

## Out of scope

Collection creation and mutation, COPY, sync-collection, and vCard
properties outside the projection above (BDAY, URL, X-ABLabel and
the like), which a PUT ignores.
