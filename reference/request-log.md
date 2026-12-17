# Cross-protocol request log

`RequestLog` (in `src/request_log.rs`) is the process-scoped ring
of `RequestEntry` rows that every protocol layer appends to as it
dispatches commands. The log is exposed to harness scripts over
the JMAP HTTP listener:

- `GET /test/requests` returns a JSON array of the RETAINED
  entries across the enabled listeners, oldest first - every entry
  since the last clear, unless the ring has evicted some (below).
- `DELETE /test/requests` clears the log.
- `POST /test/fixture/reset` also clears the log alongside the
  SMTP submission log, OAuth token store, and Lua dispatcher
  call counters.

The ring is capped at `REQUEST_LOG_CAP` (100k) entries; older
entries drop off the front when full. Every `GET /test/requests`
(plain and `?stable=true`) carries the response header
`x-saehrimnir-requests-evicted`: how many rows the ring evicted since
the last clear, read under the same lock as the rows served, so the
count always describes the snapshot it came with. It is reset by
`DELETE /test/requests` and `POST /test/fixture/reset`, and it counts
the ring only (the file mirror below is uncapped). The body stays a
bare array; a whole-run assertion that a call never happened is
sound only when the header reads `0`. The snapshot clones under the
mutex, so a concurrent push waits for the clone rather than racing
the cap.

The file mirror below is written outside the ring's lock, so it and
the ring each keep a consistent order of their own, but two
concurrent recorders may land in opposite orders in the two.

## On-disk mirror (`requests.jsonl`)

The binary also streams the log to a JSON Lines file, so a failed
consumer run's artefacts show what the mock was asked and what it
answered without anyone having called `GET /test/requests` before
teardown. Location:

- default: `requests.jsonl` in the readiness file's directory. Every
  consumer passes `--readiness-file` inside its per-run artefact dir
  (ratatoskr's harness: `<artefact>/mock/readiness`), so the file
  lands beside `stderr.log` with no consumer change;
- `--request-log-file <PATH>`: explicit location;
- `--no-request-log`: no file.

A file that cannot be created is reported on stderr and skipped;
it never stops the mock booting. In-process tests
(`tower::ServiceExt::oneshot`) construct `RequestLog::new()` and
write nothing.

Each line is one JSON object, written with a single `write_all` to
an unbuffered file as it happens, so a SIGKILLed mock still leaves
every line it got to. Two kinds:

- `{"kind": "request", "protocol", "command", "received_at",
  "detail", "connection_id"}` - every `RequestEntry`, same fields as
  `GET /test/requests`.
- `{"kind": "response", "protocol", "method", "path", "query",
  "status", "received_at", "connection_id"}` - one per HTTP request
  on every HTTP listener, including admin routes and co-mounts, written
  after the handler returns. It is the OUTERMOST layer, so it also
  sees bearer-denied requests and fallback / catchall 404s that the
  per-protocol logging middleware never records. `protocol` names
  the listener, so EWS calls through the Graph co-mount read
  `"graph"`; the path tells them apart.

IMAP and SMTP have no per-request status line; their `request` lines
carry the command. Unlike the ring, the file is uncapped and is NOT
cleared by `DELETE /test/requests` or `POST /test/fixture/reset`:
it records the whole process lifetime.

## Entry shape

Each row carries:

```
{
  "protocol":     string  (tag used by the request producer),
  "command":      string  (protocol-native verb)
  "received_at":  RFC 3339 UTC timestamp, exactly nine fractional
                  digits, e.g. 2026-01-15T10:00:00.100000000Z
                  (wall clock; not byte-stable; fixed width so it
                  sorts as text; same form in the jsonl sink)
  "detail":       object  (per-protocol structured extras)
  "connection_id": optional u64  (per-TCP-connection id, omitted when
                                  the entry has no connection context)
}
```

`received_at` is a wall-clock timestamp, so rendered JSON is not
byte-identical across runs. Tests that need byte-stable output
should pass `?stable=true` (see "Stable projection" below) or
assert on `protocol` / `command` / `detail` and ignore
`received_at`.

### `connection_id`

A monotonic `u64` allocated once per accepted TCP connection (IMAP /
SMTP `serve_connection`, plus every axum HTTP connection via
`into_make_service_with_connect_info::<ConnInfo>`). Stamped onto
every entry the connection records, so harness scripts can group
the log by session without sæhrimnir locking in an aggregation
schema. Counter starts at 1 per process; resets only on restart.

Useful patterns:

- Phase 7 "one LOGIN + one SELECT per (account, folder) batch":
  group `protocol == "imap"` entries by `connection_id`, assert
  exactly one `LOGIN` per id and exactly one `SELECT <folder>`
  per (id, folder).
- HTTP keep-alive grouping: an `axum` connection that serves
  multiple Graph or Gmail requests under the same TCP socket
  produces multiple entries with the same `connection_id`; a
  fresh socket gets a fresh id.
- SMTP MAIL / RCPT / DATA per submission: every command on the
  same SMTP connection shares one id; one DATA per id is the
  per-submission count.

The field is omitted (Lua-side: `nil`) when no connection boundary
applies. Today that means test paths that use
`tower::ServiceExt::oneshot` against the HTTP routers (they bypass
`into_make_service_with_connect_info`) and direct
`RequestLog::record` calls outside any listener context.

### Stable projection

`GET /test/requests?stable=true` produces a byte-deterministic view
of the log for snapshot-style assertions:

- `received_at` is stripped from each entry.
- `connection_id` is rewritten to a 0-based first-seen dense index
  (raw ids are monotonic from process start, so absolute values
  aren't stable across restarts). Entries with no connection stay
  null and are omitted from the output. The rewriting is per
  `GET`, so two successive `?stable=true` reads of the same log
  produce identical output.

`command` is the protocol-native verb. For HTTP-based protocols
(JMAP / Graph / Gmail), the convention is `METHOD /path` with the
query string stripped; the parsed query lands inside `detail`.

## `command` and `detail` keys, per protocol

The `detail` payload is free-form JSON. Each protocol's
middleware or dispatcher picks its own key set; this is the
contract harness scripts can rely on.

### JMAP (`src/routes.rs::api`)

- `command`: the JMAP method name (e.g. `"Mailbox/get"`,
  `"Email/query"`). One entry per method-call inside a batched
  envelope; a 16-call envelope produces 16 rows that share a
  single `received_at` (entered via `RequestLog::extend` so the
  mutex is taken once).
- `detail.call_id`: the per-method `callId` from the envelope so
  tests can correlate multiple calls.
- `detail.account_id` (optional): the `accountId` argument when
  present.
- `detail.ids` (optional): the `ids[]` argument as a JSON array of
  strings, when the call carries a string-typed list (`Mailbox/get`,
  `Email/get`, future `*/set`). Absent when the field is missing
  or contains non-string entries.
- `detail.properties` (optional): the `properties[]` argument as a
  JSON array of strings. Lets a script distinguish a metadata-only
  `Email/get` (e.g. `properties=["id","keywords"]`) from a body
  fetch (`properties=[..., "bodyValues"]`) without re-deriving it
  from response shape.

### IMAP (`src/imap.rs::dispatch`)

- `command`: the verb in upper case. For `UID FETCH` /
  `UID SEARCH` etc. the sub-verb is included
  (`"UID FETCH"`); a bare `UID` with no sub-command records as
  `"UID"`.
- `detail.tag`: the IMAP tag (`a1`, `a2`, ...).
- `detail.args`: the rest of the command, with one carve-out:
  `LOGIN` records `""` and `AUTHENTICATE` records only the
  mechanism token, never the credential payload. The `+`
  continuation line for SASL is read inside the AUTH handler
  and never reaches the recorder. A command carrying client
  literals is recorded once, whole, each literal in its wire form
  `{n}\r\n<payload>`, except `APPEND`, whose literal is the whole
  message: its `detail.args` is `"<mailbox>" <n> octets`, with the
  mailbox operand still in its wire encoding (empty when the command
  does not parse). A command refused while it is being framed
  (oversized literal, `{n+}`, non-UTF-8 bytes) is answered `BAD`
  and not recorded.
- `detail.attrs` (UID FETCH only): the parsed FETCH item list as a
  JSON array of stable string labels (`"UID"`, `"FLAGS"`,
  `"INTERNALDATE"`, `"RFC822.SIZE"`, `"RFC822"`, `"RFC822.HEADER"`,
  `"RFC822.TEXT"`, `"BODY[]"`, `"BODY[HEADER]"`,
  `"BODY[TEXT]"`, `"BODYSTRUCTURE"`, `"BODY[N]"`, `"BODY[N.MIME]"`).
  Partial body fetches include the parsed `<offset.count>` suffix,
  for example `"BODY[]<0.4194304>"`.
  Empty array when the attribute list fails to parse; the raw line
  is still in `detail.args` for debugging.
- `detail.body` (UID FETCH only): `true` when any item in `attrs`
  asks for message bytes (`BODY[...]`, `RFC822*`, part / part-MIME
  fetches), `false` for metadata-only fetches (FLAGS / UID / MODSEQ
  / INTERNALDATE / BODYSTRUCTURE / RFC822.SIZE). Lets a steady-state
  script assert "no body refetch" while still permitting a flag-only
  reconciliation pass.

### SMTP (`src/smtp.rs::dispatch`)

- `command`: the verb in upper case (`"EHLO"`, `"MAIL"`,
  `"RCPT"`, `"DATA"`, ...). Empty input is recorded as
  `command: ""` so even malformed lines appear in the log.
- `detail.args`: the rest of the line. `AUTH` records only the
  mechanism token (e.g. `"PLAIN"`); the SASL initial-response is
  redacted. The 334 continuation line is read inside `cmd_auth`
  and produces no row, even when rejected for invalid UTF-8.
- `INVALID_COMMAND`: one row for an undecodable UTF-8 command line, with
  `detail` equal to `{ "reason": "invalid_utf8" }`. The line may contain
  credentials, so its bytes are omitted.
- `DATA_END`: one extra row per received DATA payload, appended after
  the terminating `.` is read and before any `DATA_END` Lua override
  decides the reply (so a dropped or refused message is logged too).
  `detail.message_id` is the Message-ID without angle brackets (`""`
  when absent - the same value the hook's `req.payload` carries),
  `detail.size` the payload octet count after dot-unstuffing, and
  `detail.subject` the decoded Subject (`null` when absent), and
  `detail.attempt` the process-wide attempt number. The body is never
  logged.
- `SUBMISSION`: the attempt's one terminal row, `{ attempt, outcome }`
  (`"accepted"` with `seq` and one of `file` / `spool_error` /
  `spool: "off"`; `"refused"` with `code`; `"dropped"`). `SPOOL`: one
  row at startup giving the spool's state. Both are specified in
  `reference/ratatoskr-smtp-surface.md` § "Submission spool".

### Microsoft Graph (`src/listener.rs::with_request_tap`)

Driven by an axum middleware that records every request matching
the Graph router (the catchall 404 included).

- `command`: `"<METHOD> <path>"` with query string stripped
  (e.g. `"GET /v1.0/me/mailFolders"`,
  `"PATCH /v1.0/me/events/ev-001"`).
- `detail.query`: the raw query string (or `null` if absent).

A successful direct message PATCH on either `/v1.0/me/messages/{id}`
or `/v1.0/users/{user}/messages/{id}` carrying the
`SystemTime 0x3FEF` extended property also appends an acknowledgement.

- `command` is `"deferred-send"` and `protocol` is `"graph"`.
- `detail.message_id` is the path message id, and `detail.hold_until`
  is the release-time string as supplied by the client.
- The acknowledgement has a null `connection_id`. Failed PATCHes
  and refused `$batch` stamps produce no acknowledgement row.

Mutating endpoints in `src/graph/calendar.rs` additionally append
their own row carrying the parsed body:

- `POST /v1.0/me/calendars/{calendar}/events`,
  `POST /v1.0/me/calendar/events`, and `PATCH /v1.0/me/events/{event}`
  (and their `/v1.0/users/{user}/...` forms): `detail.body` is the
  parsed JSON body the client sent. The singular POST command records
  the route addressed by the client, with the selected calendar id
  absent from the row.
- `DELETE /v1.0/me/events/{event}`: `detail.id` is the path id
  the client targeted.
- `POST /v1.0/me/events/{event}/{accept|decline|tentativelyAccept}`
  (and the calendar-scoped
  `/v1.0/me/calendars/{cal}/events/{event}/{action}` form): the RSVP
  row carries `detail.event`, `detail.action`, and `detail.response`
  (the resolved Graph `responseStatus.response` value the mock durably
  recorded against the authenticated user's attendee).

The calendar-scoped GET / PATCH / DELETE
(`/v1.0/me/calendars/{cal}/events/{event}`) and their
`/v1.0/users/{user}/...` forms record the same `detail.body` /
`detail.id` rows as the mailbox-scoped variants.

A 404 from PATCH / DELETE on an unknown event short-circuits
before the body is parsed, so the second-row body / id detail is
absent in that case (the middleware envelope row is still
recorded).

### Gmail (`src/listener.rs::with_request_tap`)

Same shape as the Graph middleware:

- `command`: `"<METHOD> <path>"` with query string stripped.
- `detail.query`: the raw query string (or `null` if absent).

One Gmail mutation records a second, body-carrying row:
`PATCH /gmail/v1/users/me/settings/sendAs/{sendAsEmail}` adds
`detail.body` (through `body_detail`, so the size cap applies) plus
`detail.account` (the bearer-resolved account) and
`detail.sendAsEmail`, recorded before the not-found check so a
mis-targeted write is still observable. The other Gmail mutations
record only the middleware row.

### Announce triggers (`src/announce.rs`)

A fixture `[[announce]]` trigger applies a change step before a
nominated request is served (see
[fixture change triggers](fixture-format.md#request-ordered-change-triggers-optional)).
Each fire appends a row under the held request's protocol tag before
that request's own log row. Other requests can log in between.

- `command`: `"ANNOUNCE <step id>"`.
- `detail.announce`: always `true` - the key to filter on.
- `detail.step` / `detail.nth`: the step id and which matching request
  it fired before.
- `detail.request`: the request line without its query string.
- `detail.applied`: `true` on success, with `detail.state` carrying
  the post-mutation primary state token.
- On failure `applied` is `false` and `detail.error` explains why
  (the script was exhausted, or the cursor was not at the named step).
  Both are authoring faults; they are recorded rather than swallowed
  because a trigger that quietly did nothing leaves a race gate
  passing while proving nothing.

For `hold_until`, the ANNOUNCE row also carries an integer
`detail.barrier_id`. The request row lists its ids in
`detail.barrier_ids` before waiting. An `ANNOUNCE BARRIER <step id>` row
uses the held request's protocol and connection id and reports
`detail.barrier_id`, `detail.request`, and `detail.outcome`
(`released`, `timeout`, or `reset`). Look up the outcome by id.
Reset outcomes can appear in the freshly cleared request log.

### CalDAV (`src/caldav/mod.rs::dispatch`)

Every CalDAV request records a middleware-style row:

- `command`: `"<METHOD> <path>"` (the extension verbs `PROPFIND` /
  `REPORT` / `MKCALENDAR` / `MOVE` included, and an unmodelled verb
  the listener answers 405). `path` is the request path; a `MOVE`'s
  `Destination` is not recorded.
- `detail.query`: the raw query string (or `null`).

The explicit scheduling-outbox POST
(`POST /calendars/{user}/outbox/`, the iTIP REPLY the client submits
during an RSVP) additionally appends a second row:

- `detail.schedule_reply`: `true`.
- `detail.originator` / `detail.recipient`: the `Originator` /
  `Recipient` headers (the replying user and the organizer).
- `detail.itip`: the raw `text/calendar` iTIP REPLY body.

The durable per-attendee `PARTSTAT` change lands via the follow-up
PUT (a normal event write), not the outbox POST.

### CardDAV, Google Calendar, and People

`carddav`, `gcal`, and `people` record `command` as
`"<METHOD> <path>"` and `detail.query` as the raw query string or
`null`. Google Calendar and People also support the announce rows
described above.

### EWS

`ews` request rows use the dispatched operation as `command` and
carry an empty `detail` object, including on the Graph co-mount.
An on-disk response row uses the listener's tag.

### File downloads (`src/downloads.rs`)

`download` rows record every `GET /files/{id}[/{name}]` before any
staged delay, with `command` `"GET /files/{id}"` (the name segment
dropped) and `detail`:

- `id`: the requested download id.
- `range`: the raw `Range` header, or `null`.
- `outcome`: `"ok"`, `"not_found"`, `"status <n>"` or
  `"truncate_at <n>"` - what the fixture row stages, logged even when
  a range makes a truncation not apply.

## Adding a new protocol or detail key

The contract is purely conventional - `RequestLog::record`
takes any `serde_json::Value`. When extending, prefer:

- One row per logical request the client made; if a single HTTP
  request fans into several internal recordings, that's allowed
  (Graph mutations do this) but document it here.
- Stable, lower-snake-case keys so harness scripts can grep
  without translating.
- Values that don't carry credentials. The log is exposed
  unauthenticated on `/test/requests`; SMTP / IMAP auth verbs
  redact mechanism + payload. Anything similarly sensitive
  (bearer tokens, attachment payloads) should follow the same
  pattern.
