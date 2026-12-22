# Request log

The mock records every command a client sends, across all protocols, so a
harness script can assert "the client did / did not call X". This page is the
contract those scripts can rely on: the entry shape, the HTTP routes, the
on-disk mirror, and the `command` / `detail` keys each protocol records.

## Routes

All on the JMAP HTTP listener.

- `GET /test/requests` returns a JSON array of the retained entries across
  every enabled listener, oldest first.
- `GET /test/requests?stable=true` returns the same array in a
  byte-deterministic form (see "Stable projection").
- `DELETE /test/requests` clears the log (204).
- `POST /test/fixture/reset` also clears the log.

The in-memory log is a ring capped at 100,000 entries; the oldest rows are
dropped when it is full. Every `GET /test/requests` (plain and stable) carries
the response header `x-saehrimnir-requests-evicted`: how many rows the ring has
evicted since the last clear, read atomically with the rows served. It resets on
`DELETE /test/requests` and `POST /test/fixture/reset`. The body stays a bare
array. A whole-run assertion that a call never happened is sound only when the
header reads `0`. The header counts the ring only; the on-disk mirror is
uncapped.

## Entry shape

```
{
  "protocol":      string,   lowercase tag of the recording listener
  "command":       string,   protocol-native verb (see below)
  "received_at":   string,   RFC 3339 UTC, exactly nine fractional digits,
                             e.g. "2026-01-15T10:00:00.100000000Z"
  "detail":        object,   per-protocol extras
  "connection_id": integer   optional; omitted when there is no connection
}
```

`protocol` is one of `jmap`, `imap`, `smtp`, `graph`, `gmail`, `gcal`,
`people`, `caldav`, `carddav`, `ews`, `download`.

`received_at` is the wall clock, so it is the one field that is not
byte-stable across runs. Use `?stable=true`, or assert on `protocol`,
`command` and `detail` and ignore it. The fixed width means it sorts as text.

Rows are in arrival order. Rows recorded concurrently from different
connections have no defined relative order.

### `connection_id`

A `u64` allocated once per accepted TCP connection (IMAP, SMTP and every HTTP
listener), starting at 1 per process. Every row a connection records carries
it, so a script can group the log by session. For example, "one `LOGIN` and one
`SELECT` per (account, folder)" is a group-by on `connection_id` over the
`imap` rows. Several HTTP requests on one keep-alive socket share an id, and a
fresh socket gets a fresh one. All commands on one SMTP connection share an
id.

Some rows have no connection and omit the field: the `deferred-send`
acknowledgement, `ANNOUNCE <step>` rows, EWS rows, and the startup `SMTP SPOOL`
row.

### Stable projection

`?stable=true` makes the output suitable for snapshot comparison:

- `received_at` is dropped from every row.
- `connection_id` is rewritten to a 0-based dense index in order of first
  appearance in that response. Rows without a connection still omit the field.
  The rewrite is per request, so two successive reads of an unchanged log
  produce identical bytes.

## On-disk mirror (`requests.jsonl`)

The binary also streams a JSON Lines file, so a failed run's artefacts show
what the mock was asked and what it answered even if nobody read
`GET /test/requests` before teardown.

- Default location: `requests.jsonl` in the readiness file's directory.
- `--request-log-file <PATH>` sets an explicit location.
- `--no-request-log` writes no file.

A file that cannot be created is reported on stderr and skipped; the mock
still boots. The file is truncated at startup, uncapped, and NOT cleared by
`DELETE /test/requests` or `POST /test/fixture/reset`: it records the whole
process lifetime. Each line is written whole to an unbuffered file, so a
SIGKILLed mock still leaves every line it got to (at worst the last is torn).

Two line kinds:

- `{"kind": "request", "protocol", "command", "received_at", "detail",
  "connection_id"}`: every row of the ring, same fields as
  `GET /test/requests`. Unlike the API, `connection_id` is written as `null`
  rather than omitted.
- `{"kind": "response", "protocol", "method", "path", "query", "status",
  "received_at", "connection_id"}`: one per HTTP request on every HTTP
  listener, written after the handler returns. It also covers requests the
  ring never records: bearer-denied requests, fallback 404s, and admin routes.
  `protocol` names the listener, so EWS calls through the Graph co-mount read
  `"graph"`; the `path` tells them apart.

IMAP and SMTP have no per-request status line; their `request` lines carry the
command. Response lines are not in `GET /test/requests`.

Order in the file and order in the ring can differ for two concurrent
recorders; the file is in write order.

## `command` and `detail` keys per protocol

`detail` is a JSON object. The keys below are the ones scripts can rely on.
Secrets are never recorded: the log is served unauthenticated, so credentials
and bodies of auth exchanges are redacted or omitted.

### HTTP convention

Graph, Gmail, Google Calendar, People, CalDAV and CardDAV record
`command` as `"<METHOD> <path>"` with the query string stripped, and
`detail.query` as the raw query string (or `null`). Graph, Gmail, Google
Calendar and People do so for every request they route, the catchall 404
included, but not for a request refused for a missing or invalid bearer under
`[oauth] enforce`.

The contact and calendar body rows covered by this convention are the People,
Google Calendar, CalDAV, CardDAV, and Graph routes listed below. Each covered
write with a readable body appends one row after the normal request row. The
second row carries the parsed JSON, or the iCalendar or vCard text, as
`detail.body`, alongside any
identifiers the route records. When the JSON serialization of that value
exceeds 4096 bytes, including quotes and escapes for text, `detail.body` is
`{"truncated": true, "size": N}` with the serialized byte count. Bodyless
writes such as delete and move retain their documented identifiers. People
create/update and Google Calendar create/patch log `detail.body: null` when
sent an empty body. Gmail's sendAs PATCH uses the same body format.

### JMAP

One row per method call, so a batched envelope of 16 calls gives 16 rows (all
with the same `received_at`).

- `command`: the method name, e.g. `"Mailbox/get"`, `"Email/query"`.
- `detail.call_id`: the call's `callId`.
- `detail.account_id` (optional): the `accountId` argument, when a string.
- `detail.ids` (optional): the `ids` argument as an array of strings. Absent
  when missing, empty, or not an array. Non-string entries are skipped.
- `detail.properties` (optional): the `properties` argument as an array of
  strings, with the same rules. It tells a metadata-only `Email/get` apart from
  a body fetch.

Filters and result references are deliberately not recorded.

`POST /jmap/upload/{accountId}` records `command` `"Blob/upload"` with
`detail.account_id`.

### IMAP

One row per command line, even when `UID FETCH 1:*` matches many messages.

- `command`: the verb in upper case; `UID` commands include the sub-verb
  (`"UID FETCH"`, `"UID SEARCH"`, `"UID STORE"`). A bare `UID` records as
  `"UID"`.
- `detail.tag`: the client's tag.
- `detail.args`: the rest of the line, except `LOGIN` records `""` and
  `AUTHENTICATE` records only the mechanism token. The SASL continuation line
  is never recorded. A command with client literals is recorded once, whole,
  each literal in its wire form `{n}\r\n<payload>`. `APPEND` records
  `"<mailbox>" <n> octets` instead (empty when the command does not parse),
  with the mailbox still in its wire encoding. A line refused while being
  framed (oversized literal, `{n+}`, non-UTF-8) is answered `BAD` and not
  recorded.
- `detail.attrs` (`UID FETCH` only): the parsed FETCH item list as an array of
  labels: `"UID"`, `"FLAGS"`, `"INTERNALDATE"`, `"RFC822.SIZE"`,
  `"ENVELOPE"`, `"MODSEQ"`, `"BODYSTRUCTURE"`, `"RFC822"`, `"RFC822.HEADER"`,
  `"RFC822.TEXT"`, `"BODY[]"`, `"BODY[HEADER]"`, `"BODY[TEXT]"`,
  `"BODY[HEADER.FIELDS (FROM SUBJECT)]"` and its `HEADER.FIELDS.NOT` form
  (names upper-cased, in the order sent),
  `"BODY[1.2]"` and `"BODY[1.2.MIME]"` (the part path as sent). `BODY.PEEK` is
  labelled `BODY`. A partial fetch carries its range, e.g.
  `"BODY[]<0.4194304>"`. The array is empty when the list fails to parse; the
  raw line is still in `detail.args`.
- `detail.body` (`UID FETCH` only): `true` when any item asks for message bytes
  (`BODY[...]` and `RFC822*`), `false` for metadata-only fetches. It lets a
  script assert "no body refetch" while permitting a flag-only pass.

### SMTP

- `command`: the verb in upper case (`"EHLO"`, `"MAIL"`, `"RCPT"`, `"DATA"`,
  ...). An empty line records `""`.
- `detail.args`: the rest of the line, except `AUTH` records only the
  mechanism token (`"PLAIN"`). The SASL response is never recorded.
- `INVALID_COMMAND`: a command line that is not valid UTF-8. `detail` is
  `{"reason": "invalid_utf8"}`; the bytes are omitted because the line may hold
  credentials.
- `DATA_END`: one extra row per received DATA payload, after the terminating
  `.` and before any fault-injection override decides the reply, so a dropped
  or refused message is logged too. `detail.attempt` is the process-wide
  attempt number, `detail.message_id` the Message-ID without angle brackets
  (`""` when absent), `detail.size` the payload octet count after
  dot-unstuffing, and `detail.subject` the decoded Subject (`null` when
  absent). The body is never logged.
- `SUBMISSION`: the attempt's one terminal row. `detail.attempt` joins it to
  `DATA_END`. `detail.outcome` is `"accepted"` (with `seq`, and one of `file`,
  `spool_error` or `spool: "off"`), `"refused"` (with `code`), or `"dropped"`.
- `SPOOL`: one row at startup (no connection) giving the spool's state:
  `{dir}`, `{dir, error}` or `{disabled: true}`.

The `SUBMISSION` and `SPOOL` fields are specified with the spool in
`docs/protocols/smtp.md`.

### Microsoft Graph

- Every request: the HTTP convention above.
- A successful direct message `PATCH` on `/v1.0/me/messages/{id}` or
  `/v1.0/users/{user}/messages/{id}` carrying the `SystemTime 0x3FEF`
  extended property appends an acknowledgement with `command`
  `"deferred-send"`, `detail.message_id` (the path id) and `detail.hold_until`
  (the release time string as sent), and no connection id. A failed `PATCH` or
  a refused `$batch` stamp records nothing.
- Event writes append a row with the same method and path as the HTTP row.
  The path preserves percent-encoding and the scope used in the request
  (`/v1.0/me/...` or `/v1.0/users/{userId}/...`):
  - `POST` event create (calendar-scoped, or the singular
    `/calendar/events`) and `PATCH` event: `detail.body`. The singular create
    records the route as addressed, without a calendar id.
  - `DELETE` event: `detail.id`.
  - RSVP `POST .../events/{event}/{accept|decline|tentativelyAccept}`:
    `detail.event`, `detail.action`, and `detail.response`, the resolved
    `responseStatus.response` recorded for the authenticated attendee.
- Master category writes (`POST`, `PATCH`, `DELETE` on
  `/v1.0/me/outlook/masterCategories[/{id}]` and
  `/v1.0/users/{userId}/outlook/masterCategories[/{id}]`) append a row
  with the same method and path as the HTTP row, preserving percent-encoding.
  The row carries `detail.body` (`POST`, `PATCH`) or `detail.id` (`DELETE`).

An event `PATCH` or `DELETE` on an unknown event is refused before its second
row, so only the HTTP-convention row exists.

### Gmail

- Every request: the HTTP convention above.
- `PATCH /gmail/v1/users/me/settings/sendAs/{sendAsEmail}` appends a row with
  `detail.body`, `detail.account` (the bearer-resolved account) and
  `detail.sendAsEmail`, recorded before the not-found check so a mis-targeted
  write is still visible. Its `command` has the same encoded path as the
  normal request row, while `detail.sendAsEmail` is the decoded address. No
  other Gmail route adds a second row.

### Google Calendar

- Every request: the HTTP convention above.
- Event writes append a row with the same encoded path in `command` as the
  normal request row. `POST .../events` and `PATCH .../events/{id}`
  record `detail.body`; `DELETE .../events/{id}` records `detail.id`;
  `POST .../events/{id}/move` records `detail.id` and `detail.destination`.

### People

- Every request: the HTTP convention above.
- Single-person read `GET /v1/people/{id}` records only the normal request row.
- Write verbs append a row with the same encoded path in `command` as the
  normal request row. Where present, `detail.id` is the normalized contact
  ID. `:createContact` records `detail.body`;
  `:updateContact` records `detail.updatePersonFields` and `detail.body`;
  `:updateContactPhoto` records `detail.id` and, when a body is supplied,
  `detail.body`; `:deleteContactPhoto` and `:deleteContact` record `detail.id`.

### CalDAV

- Every request: the HTTP convention above, including the extension verbs
  (`PROPFIND`, `REPORT`, `MKCALENDAR`, `MOVE`) and unmodelled verbs the
  listener answers 405. A `MOVE`'s `Destination` is not recorded.
- A PUT handled by the event write route with nonempty UTF-8 text appends a
  row with `detail.body` as the iCalendar string or truncation marker. The row
  uses the same encoded path and connection id as the request row and is
  recorded before iCalendar validation and write preconditions.
- The scheduling-outbox `POST /calendars/{user}/outbox/` (the iTIP REPLY sent
  during an RSVP) appends a second row with `detail.schedule_reply: true`,
  `detail.originator` and `detail.recipient` (the headers of those names, or
  `null`) and `detail.itip` (the raw body). The durable `PARTSTAT` change lands
  through the follow-up event `PUT`, not the outbox.

### CardDAV

- Every request: the HTTP convention above.
- A PUT handled by the contact write route with nonempty UTF-8 text appends
  a row with `detail.body` as the vCard string or truncation marker. The row
  is recorded before vCard validation and write preconditions.

### EWS

`command` is the dispatched operation, and `detail` is an empty object, on the
EWS listener and the Graph co-mount alike. The protocol tag is always `"ews"`
and no connection id is recorded.

### File downloads

`download` rows record every `GET /files/{id}[/{name}]`, before any staged
delay, with `command` `"GET /files/{id}"` (the name segment dropped) and:

- `detail.id`: the requested download id.
- `detail.range`: the raw `Range` header, or `null`.
- `detail.outcome`: what the fixture row stages, whether or not the request
  triggers it: `"ok"`, `"not_found"`, `"status <n>"` or `"truncate_at <n>"`. A
  range request that makes a truncation not apply still reads `truncate_at`.

### Announce triggers

A fixture `[[announce]]` trigger applies a change step before a nominated
request is served (see
[fixture change triggers](fixture-format.md#request-ordered-change-triggers-optional)).
Triggers fire on the Graph, Gmail, Google Calendar and People listeners. Each
fire appends a row under the held request's protocol tag, before that request's
own row (other requests can log in between). It has no connection id.

- `command`: `"ANNOUNCE <step id>"`.
- `detail.announce`: always `true`, the key to filter on.
- `detail.step`, `detail.nth`: the step id, and which matching request it fired
  before.
- `detail.request`: the request line (`"<METHOD> <path>"`).
- `detail.applied`: `true` on success, with `detail.state` the post-mutation
  primary state token.
- On failure `applied` is `false` and `detail.error` says why: the script was
  exhausted, or the cursor was not at the named step (then also
  `detail.status`). Both are authoring faults, recorded rather than swallowed
  because a trigger that quietly did nothing leaves a race gate passing while
  proving nothing.

With `hold_until`, the ANNOUNCE row also carries an integer
`detail.barrier_id`, and the held request's own row lists its ids in
`detail.barrier_ids` before it waits. When the hold ends, an
`ANNOUNCE BARRIER <step id>` row is appended under the held request's protocol
and connection id, with `detail.barrier_id`, `detail.request` and
`detail.outcome` (`"released"`, `"timeout"` or `"reset"`). Look the outcome up
by id. A `reset` outcome can appear in a freshly cleared log.
