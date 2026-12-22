# Google People API

Use `http://127.0.0.1:<PEOPLE>/v1` with the port from the readiness
file (`--people-port`). People has its own listener, separate from
[Gmail](gmail.md). A recognized bearer token selects the account for
reads and writes. Otherwise the primary account is used unless
`[oauth] enforce = true` requires a valid [bearer token](oauth.md).

## Sync personal contacts

Declare [contact folders and contacts](../fixture-format.md#contact-folders-and-contacts-optional).
Connections span all folders in the account. A contact with id `ada`
has resource name `people/ada`. For a single read use
`GET /v1/people/ada?personFields=metadata,names,emailAddresses`.
The personal routes also accept `people%2Fada` in the id segment.
Colons in the id can be literal or encoded as `%3A`. For example,
read `people/team:ada` at `GET /v1/people/team:ada?personFields=names`.

1. Start with `GET /v1/people/me/connections?personFields=metadata,names,emailAddresses&pageSize=100`.
   Include `metadata` if you plan to update contacts.
2. Read `connections[]`. While the response has `nextPageToken`, repeat
   the request with that value as `pageToken`. Only the last page has
   `nextSyncToken`, even for an empty address book.
3. On the next poll send the same mask and `syncToken` set to the saved
   `nextSyncToken`. This returns the net changes in one response,
   ignoring `pageSize` and `pageToken`. Apply new and updated Persons
   first, then remove records with `metadata.deleted: true` by
   `resourceName`. Save the new token even if `connections` is empty.
4. An unknown or expired token returns HTTP 410 with reason `expired`.
   Restart without either token.

`totalPeople` and `totalItems` both count the whole inventory on a full
list, or the returned changes on a delta. The token tracks the account,
so an unrelated write can advance it without changing any contacts.
The current token gives `connections: []` and the same token back.

## Other contacts, groups and directory

The [fixture](../fixture-format.md#google-only-contact-surfaces-optional)
defines these read-only collections separately from personal contacts.

| GET under `/v1/` | Required mask | Result |
|---|---|---|
| `otherContacts` | `readMask` | `otherContacts[]` from `[[other_contact]]`, `totalSize` and a final `nextSyncToken` |
| `otherContacts/{id}` | `personFields` | One Person with resource name `otherContacts/{id}`, or 404 |
| `contactGroups` | None | `contactGroups[]` from `[[contact_group]]` and `totalItems`, even when empty |
| `people:listDirectoryPeople` | `readMask` | `people[]` from `[[directory_person]]` |
| `people:searchDirectoryPeople?query=ada` | `readMask` | Matching `people[]` |

These lists and the full connections list sort by fixture id. `pageSize`
defaults to 100 and is clamped to 1 through 1000. `nextPageToken` is
`p.<offset>` into the current result. A malformed `pageToken` or an
offset beyond the end returns 400. Keep the fixture stable during a walk.

- Other contacts always return a full list, even with a known `syncToken`.
  The seed, current state and retained states are accepted. Other tokens
  return 410 `expired`.
- Groups expose `resourceName`, `name`, the same `formattedName` and
  `groupType: "USER_CONTACT_GROUP"`. `groupFields` is ignored. Use the
  group resource name when writing memberships.
- Directory lookup requires `directory = true` on the account or, when
  omitted, at least one directory row. A valid mask with no access
  returns 403 `forbidden`. With access, no matches gives 200 and an empty
  list. Search matches a case-insensitive substring of the display name,
  an email address or an organization name. Missing or empty `query`
  matches everyone. Spaces are significant.
- Groups and directory responses have no sync token.

## Search personal contacts

`GET /v1/people:searchContacts?query=ada%20l&readMask=names,emailAddresses`
searches personal contacts only. The mock trims the query and matches
a case-insensitive phrase prefix at the start of a field or after any
non-alphanumeric character. It checks display name, email, phone and
organization name. `ada l` matches `Ada Lovelace` but `ovelace` does
not. Missing `query` is 400. An empty query returns `{"results":[]}`.

Read each Person at `results[].person`. Results are id-sorted and
limited to `pageSize` (default or zero means 10, maximum 30).
There is no continuation. Sending `pageToken` returns 400.

## Field masks

Use comma-separated, case-sensitive field names. A required mask that is
missing or blank, or an unknown field, returns 400 `INVALID_ARGUMENT`.
`resourceName` and `etag` survive every read mask. Tombstones always
include `metadata.deleted: true`. Live records have `deleted: false`
when `metadata` is requested. Unavailable fields are generally absent.
`emailAddresses` can be an empty array.

Connections and personal GET require `personFields`. Personal search
requires `readMask`. On create and update, optional `personFields` limits
the response only. Omit it to get the whole Person.

- The fields the mock can return are `addresses`, `biographies`,
  `emailAddresses`, `memberships`, `metadata`, `names`, `organizations`,
  `phoneNumbers` and `photos`.
- Full masks also accept `ageRanges`, `birthdays`, `calendarUrls`,
  `clientData`, `coverPhotos`, `events`, `externalIds`, `genders`,
  `imClients`, `interests`, `locales`, `locations`, `miscKeywords`,
  `nicknames`, `occupations`, `relations`, `sipAddresses`, `skills`,
  `urls` and `userDefined`. These fields have no data.
- The other contacts **list** accepts only `emailAddresses`, `metadata`,
  `names`, `phoneNumbers` and `photos`. Its single GET accepts the full mask.

## Person shape

For a live personal contact, expect the following fields when selected.

- `resourceName` is `people/{id}`.
- `etag` and `metadata.sources[0].etag` carry the same token. The
  source also has `type: "CONTACT"` and the bare contact id. The token
  depends on the account and all People-visible content, regardless
  of mask. Restoring that content restores the earlier token.
- `names[0]` includes `displayName` and preserves the supplied
  `givenName` and `familyName`, including a family name on its own.
  With a display name alone, the last word supplies the family name
  when there are at least two words. A write through another protocol
  keeps the People name parts if the display name is unchanged.
  Changing or clearing the display name discards those parts.
- `emailAddresses[]`: `value`, and `type` only when a label is stored.
- `phoneNumbers[]`: `value`, `type` = the stored kind when present.
- `addresses[]`: `formattedValue`, `streetAddress` (street lines,
  newline-joined), `city`, `region`, `postalCode`, `country`, `type`
  (label), each only when stored.
- Preference, on emails, phones and addresses alike: every non-empty
  list marks `metadata.primary: true` on exactly one entry (the stored
  primary, else the first), and
  `metadata.sourcePrimary: true` only on a stored primary. An entry
  with neither carries no `metadata`.
- `organizations[]`, in order, each `name` / `title` / `department`
  when stored.
- `photos`: `[{ "url": <photo URI>, "metadata": { "primary": true } }]`
  when a photo is stored (an inline photo is a base64 `data:` URI), with
  no `default` key. Omitted when none is stored.
- `biographies[0].value`;
  `memberships[].contactGroupMembership.contactGroupResourceName`.

Other contacts and directory people use their full fixture ids as
resource names and `etag-{id}` as the top-level ETag. Their metadata
source types are `OTHER_CONTACT` and `DIRECTORY` respectively, without
a source ETag. They expose the display name, emails and phones.
Directory people can also have organizations.

## Create, update and delete

- `POST /v1/people:createContact` with a Person object creates
  `people/mock-contact-<n>` in the default contact folder or, failing
  that, the account's first folder. No folder gives 403 `forbidden`.
- `PATCH /v1/people/{id}:updateContact?updatePersonFields=...` replaces
  only the selected fields. Both writes return 200 with the Person.
- `DELETE /v1/people/{id}:deleteContact` needs no ETag and returns `{}`.
  A subsequent delta from before deletion includes a tombstone for a
  previously synced contact. Missing personal contacts return 404.

To replace Ada's phone list, fetch `people/ada` with
`personFields=metadata,phoneNumbers`. Send the following body to
`PATCH /v1/people/ada:updateContact?updatePersonFields=phoneNumbers`,
substituting the returned source tag.

```json
{
  "metadata": {"sources": [{"type": "CONTACT", "id": "ada", "etag": "<tag>"}]},
  "phoneNumbers": [{"value": "+15550100", "type": "work"}]
}
```

Exactly one `CONTACT` source is required. Only when its `etag` key is
absent does the top-level `etag` supply the token. It must be a nonempty
string. If present, the source id and `resourceName` must match the URL.
A stale token gives 400 `failedPrecondition` (`FAILED_PRECONDITION`).
Fetch the latest Person and reconcile changes before retrying.

`updatePersonFields` is required. It takes the full mask vocabulary
except `metadata`, `photos`, `ageRanges`, `coverPhotos` and `skills`.
A field outside it is untouched. A selected field omitted from the body,
`null` or `[]` clears the list, except that `memberships` requires at
least one group when written. A content or photo change clears the
shared modification date. The JSON body limit is 1 MiB, including
base64 for photo uploads. Larger bodies return 400.

### Writes: store or refuse

Send arrays of objects. Replace the full list for each selected field.
Unsupported nonempty values return 400 `INVALID_ARGUMENT`.

| Field | Values to send |
|---|---|
| `names` | One entry with `givenName`, `familyName` or `displayName` |
| `emailAddresses`, `phoneNumbers` | Nonempty `value`, optional `type` |
| `addresses` | `formattedValue`, `streetAddress`, `city`, `region`, `postalCode`, `country`, `type` |
| `organizations` | `name`, `title`, `department` |
| `biographies` | One `value`, optional `contentType` of `TEXT_PLAIN` |
| `memberships` | `contactGroupMembership.contactGroupResourceName` naming a declared group |

- The mock composes a display name from given and family names. It
  preserves a display-only name and its exact spelling when you echo
  the derived parts. A conflicting nonempty `displayName` or nonempty
  `unstructuredName` returns 400.
- Only emails, phones and addresses accept `metadata.sourcePrimary: true`.
  Use a boolean and select at most one preferred entry per list. The
  mock ignores output fields such as `metadata.primary`, `formattedType`,
  `canonicalForm` and `displayNameLastFirst`. Email display names from
  other protocols survive updates by matching the address. Writing an
  address with conflicting hidden names on stored duplicates gives 400.
- Empty address and organization entries are refused, as are unsupported
  address components such as `poBox`, `extendedAddress` and `countryCode`.
- On create, unknown top-level keys are refused. `photos`, `coverPhotos`,
  `ageRanges` and `skills` must be absent, `null` or `[]`. The mock
  ignores `metadata`, `resourceName` and `etag` on create.

## Photos

Upload a photo with `PATCH /v1/people/{id}:updateContactPhoto`. Supply
`photoBytes` as standard base64 in a JSON object. The optional
`personFields` string in the **body** selects fields for the returned
`{"person": ...}`. `sources` is ignored. Other keys return 400.
The decoded bytes must be nonempty and have a JPEG, PNG, GIF or WebP
signature. Otherwise the server returns 400 `INVALID_ARGUMENT`.

`DELETE /v1/people/{id}:deleteContactPhoto` succeeds even if the
contact has no photo. Set `personFields` in the **query** for a
`{"person": ...}` response. Omit it or leave it blank to get `{}`.

Both operations skip the ETag check and return 404 for an unknown
contact. Uploading identical bytes with the same media type can leave
the People ETag unchanged.

## Errors and harness controls

People errors carry `error.code`, `error.message` and
`error.errors[0].reason`. `error.status` is `INVALID_ARGUMENT` or
`FAILED_PRECONDITION` for 400, `UNAUTHENTICATED` for 401,
`PERMISSION_DENIED` for 403 and `NOT_FOUND` for 404. A 410 has no
`error.status`. Malformed parameters such as `pageSize=abc` can
return a bare 400 before People handles the request.

Use `on("people", command, fn)` in [Lua scenarios](../lua.md). A tagged override returns
**HTTP 400** with its `status` string as the reason, even for `"429"`.
A callback failure returns 500 `internalError`.

| Command | Additional request fields when supplied |
|---|---|
| `list_connections` | `sync_token`, `page_token` |
| `list_other_contacts` | `sync_token` |
| `list_contact_groups`, `list_directory_people`, `create_contact` | None |
| `search_contacts`, `search_directory_people` | `query` |
| `get_contact`, `delete_contact`, `update_contact_photo`, `delete_contact_photo` | `contact_id` |
| `update_contact` | `contact_id`, `update_person_fields` |

Single-person reads record one request row. Contact create, update and
photo update record parsed JSON bodies in an additional row. See the
[request log](../request-log.md#people).
