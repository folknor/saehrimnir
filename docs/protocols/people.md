# The People API client surface

The Google contacts client does a full `pageToken` walk of connections.
The mock also serves the `syncToken` delta path (and its 410 recovery)
for callers that send a token.

## Connection

- Real Google People API host: `https://people.googleapis.com/v1`,
  a different host from Gmail, so the mock serves People on its own
  listener (`--people-port`, sentinel line `PEOPLE`). Bearer auth
  reuses the Gmail OAuth token; reads scope to the bearer's account.
- Every error uses the Google envelope: `error.code`, `error.message`,
  `error.errors[0].reason`, plus `error.status` where the HTTP status
  has one canonical spelling (`INVALID_ARGUMENT`, `FAILED_PRECONDITION`
  for a 400 with reason `failedPrecondition`, `UNAUTHENTICATED`,
  `PERMISSION_DENIED`, `NOT_FOUND`).

## Resource names in paths

`serialize_person` projects a contact as `resourceName:
"people/{id}"`. The client keeps the slash literal when it puts a
resource name in a path (`/v1/people/{id}[:verb]`,
`/v1/otherContacts/{id}`). The People route also accepts an encoded
prefix (`/v1/people/people%2F{id}`). `fixture_contact_id` strips a decoded
or still-encoded `people/` prefix, so every form resolves the bare
fixture id.

## Endpoints

| Request | Client flow | Mock |
|---|---|---|
| `GET /v1/people/me/connections?personFields=..&pageSize=1000[&pageToken]` | `contacts_list` | Every contact of the account, id-sorted, `p.<offset>` page tokens; final page carries `nextSyncToken`. |
| same with `syncToken` | sync-token delta | Current token: empty delta, same token. Known older token: created / updated as Persons, destroyed as tombstones. Unknown / evicted: 410 `expired`. Page size defaults to 100 and is clamped to 1..1000. |
| `GET /v1/otherContacts?readMask=..&pageSize=1000[&pageToken]` | the synthetic other-contacts book | Pages `[[other_contact]]`; the final page carries `nextSyncToken`. A `syncToken` the fixture never issued is 410 `expired`; a known one still returns the full list. |
| `GET /v1/otherContacts/{id}?personFields=..` | `contact_get` of an `otherContacts/*` card | One other contact, or 404. |
| `GET /v1/people/{id}?personFields=..` | `contact_get`, and the prefetch before `updateContact` | One contact, or 404. |
| `GET /v1/contactGroups?groupFields=..&pageSize=1000` | address-book discovery | `[[contact_group]]` rows; an empty collection returns 200. |
| `GET /v1/people:searchContacts?query=&readMask=..` then `?query=Q&readMask=..[&pageSize]` | `contacts_search` (warmup, then the query) | See "Search". |
| `GET /v1/people:listDirectoryPeople` / `:searchDirectoryPeople` | `directory_search` | `[[directory_person]]` rows, substring search over name / email / organization names. Access is `Fixture::directory_permitted`, judged before search and paging: the account's `[[account]] directory = true / false`, else whether it has any directory rows. A refused account answers 403. A permitted account with no matches gets an empty page. |
| `POST /v1/people:createContact?personFields=..` | `contact_create` | See "Writes". |
| `PATCH /v1/people/{id}:updateContact?updatePersonFields=..&personFields=..` | `contact_update` | See "Writes". |
| `DELETE /v1/people/{id}:deleteContact` | `contact_delete` | Removes the contact, records `contact_destroyed`, returns `{}`; the next delta carries a tombstone. |
| `PATCH /v1/people/{id}:updateContactPhoto`, `DELETE /v1/people/{id}:deleteContactPhoto` | a patch carrying a photo | Store / clear the photo, see "Photos". |

A People content or photo edit clears the shared contact's modification
date. The Person projection and its ETag are based on People-visible
fields.

## Request log

Single-person reads record one request row. Contact create, update, and
photo update record parsed JSON bodies in an additional row. See the
[request-log contract](../request-log.md#people) for the accompanying fields.

## Field masks

Every Person-emitting route enforces its mask. The response keeps
`resourceName` and `etag` plus exactly the named fields; a named field
the record does not hold is absent.

- Required (400 `INVALID_ARGUMENT` when missing or empty):
  `personFields` on connections and both single-resource GETs,
  `readMask` on otherContacts, searchContacts and both directory
  routes.
- Optional (absent means every field): `personFields` on
  `createContact` and `updateContact`.
- Vocabulary: the People `Person` fields (`addresses`, `biographies`,
  `emailAddresses`, `memberships`, `metadata`, `names`,
  `organizations`, `phoneNumbers`, `photos`, and the rest of the
  documented list). An entry outside it is a 400 naming it. The
  otherContacts LIST takes only its documented subset
  (`emailAddresses`, `metadata`, `names`, `phoneNumbers`, `photos`);
  the single other-contact GET takes the full vocabulary because
  the client reads it with the same `personFields` as a personal contact.
- Tombstones are never masked: `metadata.deleted: true` is the only
  signal a deleted Person carries. A live Person carries
  `metadata.deleted: false` when `metadata` is requested.

## Person shape

- `resourceName`: `people/{id}` (other contacts and directory people
  carry their fixture id, which is already a resource name).
- `etag`, and `metadata.sources[0]` = `{ type: "CONTACT", id, etag }`
  with the same token: a hash of the account and the contact's full
  unmasked People projection. It moves exactly when the People-visible
  content moves, from any protocol's write, and is stable across reads
  and masks. Being content-derived, a write that restores earlier
  content revalidates the earlier token: a precondition against the
  current value, not a revision counter.
- `names[0]` includes `displayName` and preserves the supplied
  `givenName` and `familyName`, including a family name on its own.
  With a display name alone, the last word supplies the family name
  when there are at least two words. A write through another protocol
  keeps the People name parts if the display name is unchanged.
  Changing or clearing the display name discards those parts.
- `emailAddresses[]`: `value`, and `type` only when a label is stored
  (a fabricated one would read back as a label nobody wrote).
- `phoneNumbers[]`: `value`, `type` = the stored kind when present.
- `addresses[]`: `formattedValue`, `streetAddress` (street lines,
  newline-joined), `city`, `region`, `postalCode`, `country`, `type`
  (label), each only when stored.
- Preference, on emails, phones and addresses alike: every non-empty
  list marks `metadata.primary: true` on exactly one entry (the stored
  primary, else the first - `effective_primary`), and
  `metadata.sourcePrimary: true` only on a stored primary. An entry
  with neither carries no `metadata`.
- `organizations[]`, in order, each `name` / `title` / `department`
  when stored.
- `photos`: `[{ "url": <photo URI>, "metadata": { "primary": true } }]`
  when a photo is stored (an inline photo is a base64 `data:` URI), with
  no `default` key, which the client reads as a provided photo rather than
  a generated letter avatar. Omitted when none is stored.
- `biographies[0].value`;
  `memberships[].contactGroupMembership.contactGroupResourceName`.
- Other contacts and directory people project emails and phones the
  same way; directory people also carry their `organizations`.

## Search

`people:searchContacts` searches the account's personal contacts
(not other contacts, not the directory). A missing `query` is 400; an
empty one is the client's warmup and answers `{ "results": [] }`. A
contact matches when the query is a case-insensitive phrase prefix
starting at a word boundary of its name, an email address, a phone
number or an organization name (`ada l` matches `Ada Lovelace`, `ovelace` does
not). Results are `{ "results": [{ "person": Person }] }`, id-sorted.
The real endpoint does not page: `pageSize` absent or 0 means 10, above
30 is capped to 30, no `nextPageToken` is ever emitted, and a `pageToken` is
refused rather than silently replaying page one. The client filters by
group membership after the cap, as against real Google.

## Writes: store or refuse

`createContact` and `updateContact` never acknowledge a field they did
not store. One decoder (`decode_write`) turns the written fields into
fixture changes or a 400 `INVALID_ARGUMENT` naming the first field the
fixture `Contact` cannot hold.

Stored: email `value` + `type` (label), phone `value` + `type` (kind),
address `formattedValue` / `streetAddress` / `city` / `region` /
`postalCode` / `country` / `type`, every `organizations` entry
(`name` / `title` / `department`), and `metadata.sourcePrimary: true`
on an email, phone or address entry as that entry's preference. An
email's per-address display name (Graph's `emailAddress.name`) has no
People spelling; it carries from the stored entry with the same address
(`carry_hidden`), so a People update does not erase it. The merged
contact must pass `Contact::check_preferences`.

Refused:

- more than one `metadata.sourcePrimary: true` in one field;
- `metadata.sourcePrimary: true` on a field with no preference slot
  (`names`, `organizations`, ...), or a non-boolean `sourcePrimary`;
- an address `poBox`, `extendedAddress` or `countryCode` (no slot), an
  address or organization entry carrying no value;
- more than one `names` or `biographies` entry;
- writable name fields beyond `givenName` / `familyName` /
  `displayName`, including a non-empty `unstructuredName`. The
  output-only `displayNameLastFirst` is ignored.
- Organization keys beyond `name` / `title` / `department` or a biography
  `contentType` other than `TEXT_PLAIN`.
- on create, any output-only content field carrying something: the
  Person fields a read can return but `updatePersonFields` cannot name,
  other than `metadata` (`photos`, `coverPhotos`, `ageRanges`,
  `skills`). Missing, `null` and `[]` say nothing; every other shape
  (`[{}]`, `{}`, `""`, `false`) is refused rather than read as empty.
  Photo bytes go through `updateContactPhoto`. `metadata`,
  `resourceName` and `etag` are bookkeeping a client echoes from a
  read, and are ignored;
- a membership naming a contact group the account does not declare;
- any other writable Person field (`birthdays`, `urls`, ...) carrying
  a value.

Output-only keys (`formattedType`, `canonicalForm`, the rest of an
entry's `metadata`) are ignored. A selected field that is absent or
empty clears. A name write composes the display name from its given
and family parts when supplied. A display-only write stores
`displayName`, and a write that echoes its derived parts keeps the
exact display spelling. The mock returns 400 `INVALID_ARGUMENT` for any
other non-empty `displayName` that conflicts with the supplied parts.
Google treats `displayName` as output-only.

- **Create.** Every writable field present in the body is decoded
  before an id is minted, so a refusal mints nothing. The contact lands
  in the account's default contact folder (else its first; an account
  with no folder answers 403), gets `mock-contact-<n>` through
  `Fixture::mint_contact_id`, and records `contact_created`, so it
  surfaces on every protocol.
- **Update.** `updatePersonFields` is required and selects what is
  written: the client re-sends the whole prefetched Person, and a field
  outside the mask is left alone even when the body carries it. An
  unknown mask entry is a 400, and so is selecting `memberships`
  without a membership. The precondition is the body's unique `CONTACT`
  source etag (or, when that source carries none, the top-level
  `etag`), compared under the same write guard as the write; a
  mismatch is 400 with reason `failedPrecondition`, which the client
  classifies as a concurrency conflict. No `CONTACT` source, or
  several, is a malformed request. The update records
  `contact_updated`.

## Photos

- **`PATCH /v1/people/{id}:updateContactPhoto`**, body
  `{ "photoBytes": <standard base64>, "personFields"?: "..." }`
  (`sources` is accepted and ignored; any other key is a 400). The
  bytes must decode and be a JPEG, PNG, GIF or WebP
  (`ContactPhoto::sniff`); anything else is 400 `INVALID_ARGUMENT`. The
  photo is stored inline, `contact_updated` is recorded, and the
  response is `{ "person": Person }`, projected through the body's
  `personFields` when given (the client sends none and discards the
  response).
- **`DELETE /v1/people/{id}:deleteContactPhoto[?personFields=..]`**
  clears the photo and records `contact_updated`; on a contact with no
  photo it is a no-op success. The response is `{ "person": Person }`
  when `personFields` is given, else `{}`.
- Neither verb takes an etag precondition, as on the real API. The
  contact etag hashes the projection, photo included, so it moves on
  every photo write. Both 404 an unknown contact, scoped to the bearer
  account.

## Things that WILL break sync if wrong

- A pre-final connections page that emits `nextSyncToken`.
- A 200 instead of 410 on an unknown sync token.
- `{}` instead of `{"connections": [], ...}` on an empty delta.
- A 404 on `/v1/contactGroups`.
- A versioned update requires a unique `CONTACT` source ETag. For an
  unversioned update with CONTACT metadata and no source ETag, the
  client can use the prefetched Person's top-level ETag.
