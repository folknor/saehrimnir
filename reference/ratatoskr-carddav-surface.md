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
(display name), EMAIL, TEL, ORG, TITLE, or NOTE. Unsupported
properties match no cards. Without a usable text filter it returns
the whole book. Results carry the same properties as multiget.
Other REPORT bodies on an existing book return 400.

GET returns the vCard with `Content-Type: text/vcard; charset=utf-8`
and an ETag.

## vCard projection

GET and REPORT emit vCard 3.0 with CRLF line endings. UID is the
contact id. FN holds the display name and N repeats it in the
family-name slot. The projection emits EMAIL, TEL (with optional
TYPE), ORG (company), TITLE, and NOTE when present.

PUT reads the same field subset and accepts folded input lines.
N supplies the family-name fallback if FN is absent. Department
and groups have no wire representation and are preserved on
updates. Setting `malformed_vcard = true` serves a card with an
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

ETags derive from the latest retained transition touching the card.
CTags derive from the latest retained transition touching a contact
in the book, including moves in or out. Both fall back to the
fixture seed and should be treated as opaque equality tokens.

## Authentication

The listener accepts any credentials by default, including requests
without credentials. With `[oauth] enforce = true`, it requires a
valid bearer token and otherwise returns 401 with
`WWW-Authenticate: Bearer`. The URL principal determines the
scope of resource lookups.

## Out of scope

Collection creation and mutation, COPY, sync-collection, and vCard
fields such as addresses and photos.
