# Request log

Use `GET /test/requests` to check which operations reached protocol
dispatch. Use `requests.jsonl` to see HTTP response codes, including
for calls absent from the in-memory log. Neither is a packet capture.

## Check a sync window

1. Pause client traffic, then send `DELETE /test/requests` on the JMAP
   port. This also removes the startup SMTP `SPOOL` row.
2. Run one sync and wait for completion.
3. Read `GET /test/requests?stable=true` and check that
   `x-saehrimnir-requests-evicted` is `0` before asserting absence.
   Filter by `protocol` and `command`. Count body rows separately for
   writes. For example, this row shows a JMAP metadata fetch.

```json
{"protocol":"jmap","command":"Email/get","detail":{"call_id":"m","account_id":"account-1","ids":["e1"],"properties":["subject"]},"connection_id":0}
```

A row means the operation reached its logging point. It can still fail.
For delivery assertions check [SMTP submissions](protocols/smtp.md) or
[fixture state](orchestration.md#inspect-state-and-logs).

## Routes

All on the JMAP HTTP listener.

- `GET /test/requests` returns a JSON array of the retained entries across
  every enabled listener, oldest first.
- `GET /test/requests?stable=true` returns the same array in a
  [stable projection](#stable-projection).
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
  "protocol":      string,   lowercase tag of the operation
  "command":       string,   protocol-native verb (see below)
  "received_at":   string,   RFC 3339 UTC, exactly nine fractional digits,
                             e.g. "2026-01-15T10:00:00.100000000Z"
  "detail":        object,   per-protocol extras
  "connection_id": integer   optional; omitted when there is no connection
}
```

`protocol` is one of `jmap`, `imap`, `smtp`, `graph`, `gmail`, `gcal`,
`people`, `caldav`, `carddav`, `ews`, `discovery`, `download`.

`received_at` is the wall clock at recording time. Its fixed width
allows text sorting. Rows are in insertion order. Concurrent connections
have no defined relative order. Delays can occur before logging.

### `connection_id`

An unsigned 64-bit id allocated once per accepted TCP connection (IMAP, SMTP and every HTTP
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
  produce identical bytes. It preserves row order and all of `detail`,
  including the spool directory, query strings and process counters.
  Those can still differ across runs.

## On-disk mirror (`requests.jsonl`)

The binary also streams a JSON Lines file, so a failed run's artefacts show
what the mock was asked and what it answered even if nobody read
`GET /test/requests` before teardown.

- Default location: `requests.jsonl` in the readiness file's directory.
- `--request-log-file <PATH>` sets an explicit location.
- `--no-request-log` writes no file.

Use a dedicated file. A [path conflict](orchestration.md#outputs-and-shutdown)
with the fixture source, readiness file, certificate, their staging files
or a reserved SMTP spool name stops startup. Other creation errors are
reported on stderr and the server continues with the in-memory log.

The server truncates the file at startup. It grows without a cap for the
whole run. Neither `DELETE /test/requests` nor `POST /test/fixture/reset`
clears it. Write errors go to stderr and do not fail the operation.
An abrupt stop can leave a partial final line.

Two line kinds:

- `{"kind": "request", "protocol", "command", "received_at", "detail",
  "connection_id"}`: every row of the ring, same fields as
  `GET /test/requests`. Unlike the API, `connection_id` is written as `null`
  rather than omitted.
- `{"kind": "response", "protocol", "method", "path", "query", "status",
  "received_at", "connection_id"}`: one per HTTP request on every HTTP
  listener reaching the response logger. The status is captured before
  a streamed body finishes, even on a truncated download. This includes
  bearer denials, fallback 404s and admin calls even when the ring has
  no corresponding row.
  `protocol` names the listener, so EWS calls through the Graph co-mount read
  `"graph"`. Linked files use `"jmap"` or `"files-tls"`. The method
  preserves HEAD. `query` is the raw string without `?` or `null`.
  `received_at` on this line is the response logging time.

IMAP and SMTP have no per-request status line; their `request` lines carry the
command. Response lines are not in `GET /test/requests`.

Order in the file and order in the ring can differ for two concurrent
recorders; the file is in write order.

## `command` and `detail` keys per protocol

`detail` is a JSON object. The keys below are the ones scripts can rely on.
IMAP and SMTP mask authentication arguments as described below.
The HTTP logs can include raw queries and selected message, contact
and calendar data. Treat logs as test data and avoid real credentials.

### HTTP convention

Graph, Gmail, Google Calendar, People, CalDAV and CardDAV record
`command` as `"<METHOD> <path>"` with the query string stripped, and
`detail.query` as the raw query string (or `null`). Graph, Gmail, Google
Calendar and People do so for every request they route, the catchall 404
included, but not for a request refused for a missing or invalid bearer under
`[oauth] enforce`. OneDrive and Google Drive upload session requests
are logged under `graph` and `gmail` even though their URLs work
without a bearer.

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

### Discovery

[Discovery](protocols/discovery.md) records `webfinger`,
`openid-configuration` or `autoconfig` under `discovery`.
`detail.prefix` is the matched prefix without a leading slash.
`resource` and `rel` appear when supplied as query parameters.
The row precedes fixture lookup, so an unknown prefix can appear.

### JMAP

An accepted `POST /jmap/api` envelope gives one row per method call.
All calls in that envelope share the same `received_at`.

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
`detail.account_id`. Session opens, JMAP blob downloads, OAuth
requests and `/test/*` calls have no dispatch rows. Look for their
response lines on disk. [Linked files](#file-downloads) log separately.

### IMAP

One row per dispatched command line, even when `UID FETCH 1:*` matches many messages.

- `command`: the verb in upper case; `UID` commands include the sub-verb
  (`"UID FETCH"`, `"UID SEARCH"`, `"UID STORE"`). A bare `UID` records as
  `"UID"`.
- `detail.tag`: the client's tag.
- `detail.args`: the rest of the line, except `LOGIN` records `""` and
  `AUTHENTICATE` records only the mechanism token. The SASL continuation line
  is never recorded. A command with client literals is recorded once, whole,
  each literal rendered as `{n}\r\n<payload>` even when sent with
  `{n+}`. `APPEND` records `"<mailbox>" <n> octets` instead (empty
  when the command does not parse), with the mailbox still in its
  wire encoding. Framing failures produce no row. See [IMAP](protocols/imap.md)
  for literal limits and capability requirements.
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
  (`BODY[...]`, `RFC822`, `RFC822.HEADER` and `RFC822.TEXT`), `false` for metadata-only fetches. It lets a
  script detect requests for bytes, including headers. `RFC822.SIZE`
  alone is metadata. An unparseable list also gives `false`.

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
  A disconnect with `record = true` counts as `"accepted"`.
  Attempt and sequence numbers survive an in-process reset.
- `SPOOL`: one row at startup (no connection) giving the spool's state:
  `{dir}`, `{dir, error}` or `{disabled: true}`.

The `SUBMISSION` and `SPOOL` fields are specified with the spool in
[SMTP](protocols/smtp.md#submission-spool).

### Microsoft Graph

- Graph follows the HTTP convention above, once per `POST /v1.0/$batch`.
  Its individual items do not get separate HTTP rows.
- A successful direct message `PATCH` on `/v1.0/me/messages/{id}` or
  `/v1.0/users/{user}/messages/{id}` carrying the `SystemTime 0x3FEF`
  extended property appends an acknowledgement with `command`
  `"deferred-send"`, `detail.message_id` (the path id) and `detail.hold_until`
  (the release time string as sent), and no connection id. A failed `PATCH` or
  a refused `$batch` stamp adds no acknowledgement.
- Event writes append a row with the same method and path as the HTTP row.
  The path preserves percent-encoding and the scope used in the request
  (`/v1.0/me/...` or `/v1.0/users/{userId}/...`):
  - `POST` event create (calendar-scoped, or the singular
    `/calendar/events`) and `PATCH` event: `detail.body`. The singular create
    records the route as addressed, without a calendar id.
  - `DELETE` event: `detail.id`.
  - RSVP `POST .../events/{event}/{accept|decline|tentativelyAccept}`:
    `detail.event`, `detail.action`, and `detail.response`, the
    `responseStatus.response` the action asks for. The row records the request,
    so it exists even when the event lookup then answers 404.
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
  normal request row, while `detail.sendAsEmail` is the decoded address. A
  request answered by a Lua callback, or refused for invalid JSON, gets no
  such row. No other Gmail route adds a second row.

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

Both mounts use `ews`, an empty `detail` and no connection id.
Recognized SOAP operations log `POST /EWS <operation>`, for example
`POST /EWS FindItem`. An unrecognized operation has no dispatch row.
Canonical Autodiscover requests use `POST /autodiscover/autodiscover.svc`
for SOAP and `POST /autodiscover/autodiscover.xml` for POX.
Other Autodiscover paths use `POST <path>`.

### File downloads

`download` rows record GET and HEAD on `/files/{id}[/{name}]`, before any staged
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
- On failure `applied` is `false`. Exhaustion gives a string
  `detail.error`. A cursor mismatch or rejected operation gives the
  step error object in `detail.error` and its HTTP code in `detail.status`.
  Check this row even if the triggering request succeeded.

With `hold_until`, a successful ANNOUNCE row also carries an integer
`detail.barrier_id`, and the held request's own row lists its ids in
`detail.barrier_ids` before it waits. When the hold ends, an
`ANNOUNCE BARRIER <step id>` row is appended under the held request's protocol
and connection id, with `detail.barrier_id`, `detail.request` and
`detail.outcome` (`"released"`, `"timeout"` or `"reset"`). Look the outcome up
by id. A `reset` outcome can appear in a freshly cleared log.
