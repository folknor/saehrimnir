# Running sæhrimnir

Start one process per independent test run. The two required arguments
are `--fixture PATH` and `--readiness-file PATH`. Run `saehrimnir --help`
for the complete flag list. The server binds IPv4 loopback (`127.0.0.1`)
and writes diagnostics, including each bound address, to stderr. Pass
the addresses to your client in its own configuration.

## Run a sync check

This Python 3 example runs from a checkout with `saehrimnir` on PATH.
You can also save it as `check.py` and run
`python3 check.py "$(brokkr build saehrimnir --debug)"`. It gives the
server a fresh directory under the current directory and leaves the
logs there for inspection.

```python
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from urllib.request import Request, urlopen

binary = sys.argv[1] if len(sys.argv) > 1 else "saehrimnir"
directory = Path(tempfile.mkdtemp(dir=".", prefix="sync-"))
ready = directory / "ready"
print("Run directory", directory)
server = subprocess.Popen([binary, "--fixture", "fixtures/jmap-incremental.toml",
                           "--readiness-file", str(ready), "--listeners", "jmap"])
try:
    deadline = time.monotonic() + 10
    while not ready.exists():
        if server.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError("Server failed to start. Check stderr.")
        time.sleep(0.02)
    ports = dict(line.split() for line in ready.read_text().splitlines())
    base = "http://127.0.0.1:" + ports["JMAP"]

    def post(path, body):
        req = Request(base + path, data=json.dumps(body).encode(),
                      headers={"Content-Type": "application/json"})
        with urlopen(req, timeout=5) as response:
            return json.load(response)

    def query():
        result = post("/jmap/api", {
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/query", {"accountId": "account-1"}, "q"]]
        })
        return set(result["methodResponses"][0][1]["ids"])

    before = query()
    step = post("/test/fixture/step", {"expect": "new"})
    assert step["step"] == "new"
    assert query() - before == {"email-003"}
    with urlopen(base + "/test/requests?stable=true", timeout=5) as response:
        assert response.headers["x-saehrimnir-requests-evicted"] == "0"
        print(json.load(response))
finally:
    if server.poll() is None:
        server.terminate()
    try:
        code = server.wait(timeout=5)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait()
        raise
    if code:
        raise SystemExit(code)
```

## Readiness sentinel contract

Use a new path for each run. Create its parent directory first. The
server publishes the file by atomic rename after binding all selected
sockets and writing the TLS certificate. A stale file survives shutdown
and can fool a reader on the next launch. Check for early process exit
and use a startup timeout appropriate to the fixture size.

Each line is `NAME port\n`. Ports default to `0` (let the OS choose).
Pass `--<name>-port PORT` with the lowercase name to pin one, for example
`--imap-port 1143`. `--port` aliases `--jmap-port`. The default lines
appear in this order.

| Name | Service |
|---|---|
| `JMAP` | [JMAP](protocols/jmap.md), [OAuth](protocols/oauth.md), [discovery](protocols/discovery.md), [downloads](downloads.md), `/test/*` and `GET /` (returns `saehrimnir` plus a newline) |
| `IMAP` | [IMAP](protocols/imap.md) with STARTTLS |
| `SMTP` | [Submission](protocols/smtp.md) with STARTTLS by default, implicit TLS with `smtp.implicit_tls = true` |
| `GRAPH` | [Microsoft Graph](protocols/graph.md), OneDrive uploads, [EWS and Autodiscover](protocols/ews.md) |
| `GMAIL` | [Gmail](protocols/gmail.md) and Google Drive uploads |
| `CALDAV` | [CalDAV](protocols/caldav.md) |
| `CARDDAV` | [CardDAV](protocols/carddav.md) |
| `PEOPLE` | [Google People](protocols/people.md) |
| `GCAL` | [Google Calendar](protocols/gcal.md) |

`--listeners imap,smtp` selects a subset. JMAP always binds. Use any
lowercase names from the table, plus `ews` for the dedicated EWS socket.
Unselected listeners stay off even if you give them port numbers.
The following sockets need special handling.

- The dedicated EWS listener binds by default and has no readiness line.
  Use `--ews-port PORT` to pin it. EWS on Graph follows `graph` independently.
- `--imaps-port PORT` adds an implicit TLS IMAP socket and appends an
  `IMAPS` line, even if plain IMAP is off.
- `--files-tls-port PORT` adds HTTPS for `/files/...` only, with no
  readiness line. For either unannounced socket, port `0` reports the
  assigned port on stderr.

A harness requiring exactly the nine default lines should omit
`--listeners` and `--imaps-port` and reach EWS through Graph.

## Transport

All HTTP endpoints use plain HTTP/1.1 except the optional HTTPS file
server. The HTTP `Date` header is fixed at the Unix epoch. Send unencoded
bodies. A `Content-Encoding` header causes a 415 before protocol dispatch.

SMTP, IMAP and HTTPS downloads share a fresh self-signed certificate.
Trust the published PEM in your test client for this run. Names include
`localhost`, `saehrimnir.test` and `127.0.0.1`. Repeat `--tls-san NAME`
for additional names when overriding DNS. TLS handshakes have a ten-second
deadline, including after STARTTLS. The listeners support TLS 1.3 and
TLS 1.2 with extended master secret, without ALPN or client certificates.
Key exchange uses X25519MLKEM768, P-384 or X25519. A client that offers
only P-256 is refused.

## Outputs and shutdown

Use a fresh output directory separate from your fixtures. Give the
readiness file, TLS certificate and enabled request log distinct paths.
Startup also checks the temporary siblings `.<name>.tmp` used to publish
readiness and the certificate.

Startup fails if any of these outputs share a path with each other,
the fixture source or a file named by `body_path` or `data_path`.
This includes symlinks, Unix hard links and files used only in later
change steps. Multiple inputs can use the same file. Keep all inputs
and outputs clear of names reserved by the active SMTP spool.

Defaults are relative to the readiness file's directory.

| Output | Options | Startup behavior |
|---|---|---|
| `tls-cert.pem` | `--tls-cert-out PATH` | Always written, even for HTTP-only runs. Failure stops startup. |
| [`requests.jsonl`](request-log.md) | `--request-log-file PATH` or `--no-request-log` | Truncated on startup. Creation failure is reported on stderr and the in-memory log remains available. |
| [`smtp/`](protocols/smtp.md#submission-spool) | `--smtp-spool-dir PATH` or `--no-smtp-spool` | With SMTP enabled, removes earlier spool files before readiness. Use a dedicated directory. Check the `SPOOL` log entry for errors. |

SIGTERM, SIGINT and the [Lua exit helpers](lua.md) start a drain with
a one-second budget. A normal stop returns 0. Startup failures and
`mock_fail` return nonzero and print the error to stderr. A long Lua
`wait` can delay shutdown. Check the exit code even after readiness.

If your Rust harness builds its own executable from a dependency, use
this entry point in a separate process.

```rust
fn main() -> std::process::ExitCode {
    saehrimnir::run::run(std::env::args_os())
}
```

## Reproducible runs

- `--time-anchor 2026-01-01T00:00:00Z` fixes [relative timestamps](fixture-format.md#timestamps).
  Omit it or use `now` for process startup time.
- `--uidvalidity-epoch N` offsets IMAP UIDVALIDITYs by an integer from
  0 through 2147483647. `now` uses Unix seconds. For clients keeping UID
  caches across restarts, choose an offset that puts the new values above
  all previous ones. Two rapid restarts can share a second, and a mailbox
  rebuild or reset can advance faster than the clock. Even explicit `0`
  enables UIDVALIDITY changes on [reset](#reset-between-runs).
- Fix ports if comparing absolute URLs. Keep fixture files, referenced
  bytes, request order and client inputs fixed. Certificates, SMTP
  submission times, log timestamps and concurrent arrival order vary. Use the
  [stable request log](request-log.md#stable-projection) for assertions.

## Test endpoints

Use the JMAP port for all routes below. They require no credentials,
even with `[oauth] enforce = true`. For JSON send
`Content-Type: application/json`. On routes with optional JSON bodies,
omit the header for an empty request or send `{}` as JSON. A nonempty
body without a content type returns 415 and leaves state unchanged.
Invalid JSON returns 400, unsupported media types 415 and JSON bodies
over 2 MiB 413. These errors can have empty bodies.

- [Inspect state and logs](#inspect-state-and-logs)
- [Check push delivery](#check-push-delivery)
- [Inject delays and failures](#inject-delays-and-failures)
- [Reset between runs](#reset-between-runs)
- [Advance a script](#advance-a-script)
- [Deliver a message](#deliver-a-message)

### Inspect state and logs

- `GET /test/smtp/submissions` returns the [captured submissions](protocols/smtp.md).
  `DELETE /test/smtp/submissions` clears the list (204) and leaves spool files.
- `GET /test/requests` returns [dispatch events](request-log.md).
  `?stable=true` drops timestamps and renumbers connections.
  `DELETE /test/requests` clears the in-memory log and eviction count (204).
- `GET /test/fixture/identity` returns `{"name":"...","path":"...","sha256":"..."}`.
  Compare the lowercase hex digest with `sha256sum` of the source file.
  It excludes referenced files and runtime settings. The path is absolute
  for both TOML and Lua. Reset preserves the identity.
- `GET /test/snapshot-state` -> JSON projection of selected fields across all accounts.
  The arrays omit account ids. `state` is the primary account's data
  token, which can stay unchanged after a secondary account write:
  ```text
  { "name": "...", "state": "<JMAP state token>",
    "mailboxes":        [{ "id", "name", "role", "parent_id",
                           "sort_order", "is_subscribed" }],
    "emails":           [{ "id", "thread_id", "mailbox_ids",
                           "keywords", "subject", "received_at",
                           "has_attachment" }],
    "events":           [{ "id", "calendar_id", "subject",
                           "start", "end", "location" }],
    "contact_folders":  [{ "id", "display_name",
                           "parent_folder_id", "is_default" }],
    "contacts":         [{ "id", "folder_id", "display_name",
                           "emails": [{ "address", "name" }] }],
    "acls":             [{ "mailbox_id", "identifier", "rights" }],
    "public_folders":   [{ "id", "display_name", "parent_id",
                           "folder_class" }] }
  ```
  `received_at`, `start` and `end` are RFC 3339 UTC with a `Z`
  suffix and the shortest fraction (`2026-01-15T10:00:00Z`; authored
  instants are whole seconds, so a fraction appears only on an
  instant a protocol write path stored with one).
  The snapshot includes live ACLs and the public folder tree but omits
  public items, calendar definitions, groups and sending identities.
  Body bytes and attachment data are deliberately excluded; tests
  that need the wire body fetch from the protocol's GET surface.
- `GET /test/cloud/files` -> every completed cloud upload (OneDrive on
  the Graph listener, Google Drive on the Gmail listener) as
  `{ "id", "provider": "onedrive" | "gdrive", "account_id", "name",
  "mime_type", "size", "sha256", "shares" }`, ordered by id. `sha256`
  is the lowercase hex digest of the stored bytes; `shares` the sharing
  grants recorded on the file (OneDrive `type:scope`, Drive permission
  JSON). The mock serves no download of the hosted bytes, so this is
  how a harness checks them.

### Check push delivery

For Graph webhooks and Gmail Pub/Sub, use a plain HTTP receiver on
`127.0.0.1`, another IPv4 loopback address, `[::1]` or `localhost`
(which connects to `127.0.0.1`). The default port is 80. The server
checks the URL at delivery time. Other destinations can appear in
registrations and logs, but the server skips delivery and reports the
error on stderr. It does not follow redirects.

- `GET /test/push/jmap` / `GET /test/push/graph` -> what the push
  hub emitted: JMAP `StateChange` frames, and Graph change
  notifications as `{ "notification_url", "namespace", "body" }`.

  Every account transition on the live fixture (protocol write,
  scripted or announced step, raw injection, SMTP Sent filing) pushes
  once for that account, in commit order. Graph and Gmail HTTP
  callbacks run asynchronously. Gmail needs an active watch and
  matching history for automatic change notifications. Registering
  or renewing a watch also publishes the current checkpoint. Clear
  the messages after registration to isolate subsequent changes.
  Graph sends one notification body per matching subscription,
  filtered by collection and change type. The JMAP log includes frames
  even without a connected WebSocket.
- `GET /test/push/subscriptions` -> every registered Graph
  subscription as `{ "id", "account_id", "resource", "change_type",
  "notification_url", "namespace", "emits" }`, ordered by id.
  `namespace` is `personal` (`me/...`), `shared` (`users/{id}/...`,
  which also binds the subscription to *that* principal's account
  rather than the bearer's; a segment naming no declared account is
  refused 404 at create), or `public` (the org-wide public-folder
  tree). Only `personal` and `shared` emit.
- `GET /test/push/graph/excluded` -> every subscription a state
  advance deliberately skipped, as `{ "subscription_id",
  "account_id", "resource", "namespace", "reason" }`. Public-folder
  resources have no owning account and no per-account state token,
  so they are dropped individually - the personal / shared
  subscriptions sharing that account still fire. Absence from
  `/test/push/graph` alone would not prove the exclusion (the
  subscription could simply be missing).
- `GET /test/gmail/pubsub/messages` returns the published
  [Gmail Pub/Sub](protocols/gmail.md) envelopes, oldest first.
  `DELETE /test/gmail/pubsub/messages` clears this list (204) and
  leaves watches and endpoints registered.
- `POST /test/gmail/pubsub/push-endpoint` with
  `{"account_id":"account-1","url":"http://127.0.0.1:8090/push"}`
  sets the HTTP receiver for that account (204). Start your loopback
  receiver first. Registration and log entries do not confirm receipt.
- `POST /test/gmail/pubsub/publish` with
  `{"emailAddress":"test@example.com","historyId":42,"account_id":"account-1"}`
  publishes and returns an envelope (200), even without a watch. Use
  a nonnegative integer for `historyId`. The optional `account_id`
  selects the endpoint and defaults to the email string. Decode
  `message.data` as standard base64 to get the email and history id
  as JSON. This simulates a notification without changing the mailbox
  or creating a corresponding history record.

### Inject delays and failures

`GET /test/latency` returns the active delays in milliseconds (initially
`{}`). `POST /test/latency` updates the supplied keys and returns the
resulting map (200). Set a key to zero to remove it. Each value must be
an integer from 0 through 60000. Use `global_ms` for the `global` key.
The update applies all keys together. A 400 leaves the map unchanged.
An unrecognized tag can appear in the map without delaying anything.

```json
{"global_ms": 10, "per_protocol": {"graph": 50, "attachment": 100, "attachment:blob-001": 250}}
```

Each of these operations waits for `global` plus its own tag.

| Tag | Operation |
|---|---|
| `imap`, `smtp` | Command |
| `graph`, `gmail`, `gcal`, `people`, `caldav`, `carddav` | HTTP dispatch, once for a Graph batch |
| `jmap` | API envelope or blob upload |
| `download` | [Linked file](downloads.md) request, plus any fixture delay |
| `attachment` | JMAP blob download, Gmail or Graph attachment fetch (including Graph `/$value`), or IMAP UID FETCH of an attachment part |

The attachment delay also adds `attachment:<blob_id>`, using the
attachment's fixture id. This wait is separate from the protocol delay.
For the example above, a Graph fetch of `blob-001` waits 60 ms plus
360 ms. A JMAP download of that blob waits only the 360 ms. The JMAP
download delay also applies to whole messages and body blobs. Session
discovery, EWS, OAuth and admin calls have no general protocol delay.

- `POST /test/oauth/invalidate` with `{"token":"..."}` invalidates an
  active token (204) or returns 404. See [OAuth](protocols/oauth.md).
- `POST /test/jmap/fail-open` -> arm the forced JMAP session-open
  failure. All fields in `{"count":3,"sticky":false,"status":503,"message":"retry"}`
  are optional. The defaults fail three attempts with HTTP 503.
  `sticky: true` ignores the count and keeps failing until cleared.
  Use an HTTP status from 400 through 599. The response is 200 with
  `remaining` set to the count, `"sticky"` or `null` when disarmed.
  Both `GET /jmap/session` and `GET /.well-known/jmap` consume attempts
  before bearer checks. The response has the chosen status and a
  `urn:ietf:params:jmap:error:serverUnavailable` problem body.
  Clear with `{"count":0}`, `DELETE /test/jmap/fail-open` (204)
  or fixture reset.

### Reset between runs

`POST /test/fixture/reset` returns 204 on success. Pause the client
and other admin requests first, let pending callbacks finish or discard
them, and clear client sync state. Reset restores the post-load image,
including data tokens and [server quirks](fixture-format.md#server-quirks).
It does not reread the fixture or its files.
Restart for a fresh process or after editing a scenario.

- The change cursor, announce counts and Lua `call_index` counters
  rewind. Pending announce holds end with 409. Lua globals and captured
  variables survive. Latency settings and JMAP open failures clear.
- In-memory request and SMTP logs clear. Disk logs and the spool remain.
  SMTP attempt and submission numbers, connection ids and push sequence
  numbers continue.
- The OAuth store, revoked-refresh set and token counter reset. Discard
  all cached credentials and pending retries. A dropped access token
  fails bearer enforcement until reissued, but the same string can be
  minted for another account. Unknown refresh tokens can mint for the
  primary account.
- Graph `calendarView/delta` retains its separate, bounded store of
  snapshots and pages. A retained next link can still serve a frozen
  page from before reset. A retained delta link compares its snapshot
  with the restored fixture.
- Cloud uploads, sessions and files disappear. Upload ids keep advancing
  so old URLs cannot reach a new upload.
- Gmail watches, push endpoints, Pub/Sub messages, Graph and EWS
  subscriptions, queued EWS events and push logs clear. JMAP WebSockets
  stay connected. Reset emits no change notification. Already queued
  frames and in-flight HTTP deliveries may still arrive.
- Authenticated IMAP and SMTP connections keep their account binding.
  Selected IMAP sessions receive `* BYE` on their next command or
  immediately in IDLE. By default the original UIDVALIDITYs return.
  With `--uidvalidity-epoch`, reset raises them above previous values.
  If that would exceed the unsigned 32-bit maximum, reset returns
  409 with `{"error":"UIDVALIDITY is exhausted"}` and leaves the run
  intact. Restart to recover. See [IMAP](protocols/imap.md).

### Advance a script

`POST /test/fixture/step` applies the next [TOML or Lua step](fixture-format.md#incremental-change-scripts).
Send `{}` or an empty request to advance unconditionally. Prefer
`{"expect":"new"}` to catch a script out of sync. The check runs only
while a step remains. Always check the returned `step` as well.

A step commits atomically. Affected accounts each see one transition
for their tracked changes. The response summarizes changes across
accounts, but `state` is the primary account's data token. Group
operations have no entry in `changes` and do not advance account state.
`cursor` counts completed steps.

- 200 + step-applied envelope when the cursor advances:
  ```text
  { "ok": true, "fixture": "<name>", "step": "<id>",
    "applied": 1, "cursor": <new-position>,
    "changes": {
      "emails":           { "created": [], "updated": [],
                            "destroyed": [], "moved": [] },
      "mailboxes":        { "created": [], "updated": [],
                            "destroyed": [] },
      "events":           { "created": [], "updated": [],
                            "destroyed": [] },
      "contact_folders":  { "created": [], "updated": [],
                            "destroyed": [] },
      "contacts":         { "created": [], "updated": [],
                            "destroyed": [] },
      "acls":             { "granted": [], "revoked": [] }
    },
    "state": "<post-step JMAP state token>" }
  ```
  `changes.acls.granted` / `.revoked` entries are
  `{ "mailbox_id", "identifier", "owner_account_id" }` - the
  shared-folder grant the `acl_grant` / `acl_revoke` ops added or
  withdrew, with the owning account resolved for the harness (a
  revoke leaves nothing behind to resolve it from). An ACL touch
  advances both the owner's and the grantee's state token.

  `changes.emails.moved` overlaps with `changes.emails.updated`
  (a move is wire-equivalent to a `mailboxIds` update for
  delta-walking purposes). The split is presentation-only so
  a harness can distinguish move from flag-flip without
  re-walking the resulting state.
- 200 + `{"ok": true, "fixture": "...", "step": null,
  "applied": false}` when the cursor is past the script end, even with `expect`.
- 400 for an invalid body or non-string `expect`.
- 409 + `{"error": "expect mismatch", "detail": "...", "cursor_step": "...",
  "expect": "..."}` when the body's `expect` doesn't match
  the cursor's current step.
- 422 + `{"error": "step apply failed", "step": "...",
  "op_index": N, "kind": "...", "detail": "..."}` when an op
  rejects (unknown id, duplicate id, invalid patch, ...).
  `op_index` is zero-based in execution order.
  `invalidMailboxTree` reports a conflict in the final tree or
  exhausted UIDVALIDITY and names the last mailbox operation's
  index. A refused step leaves the fixture and cursor unchanged.

### Deliver a message

`POST /test/email` delivers one raw RFC 822 message on demand,
without advancing a change script. For example, with the
[first fixture](fixture-format.md#first-fixture) send

```json
{"mailbox_ids":["mb-inbox"],"raw":"From: carol@example.com\r\nSubject: Lunch?\r\n\r\nFree at noon?\r\n"}
```

The full request accepts these fields.

```text
{ "mailbox_ids": ["<id>", ...],   required, non-empty, no repeats,
                                  all in one account
  "raw": "<RFC 822 text>",        required
  "keywords": ["$seen", ...],     optional, no repeats
  "received_at": "<timestamp>",   optional, absolute or relative
  "thread_id": "<id>" }           optional non-empty string
```
An explicit empty `thread_id` returns 400. When the field is absent,
the message joins the thread its In-Reply-To or References names
if the subject matches. Otherwise it starts its own thread.
Use MIME transfer encoding such as base64 for binary parts in the
`raw` JSON string. The server keeps the message bytes and
[parses MIME](fixture-format.md#parsed-rfc-822-messages),
including headers, bodies and attachments. With no `received_at`
the message is stamped with the newest `received_at` in the whole
fixture (or `2026-01-01T00:00:00Z` when it holds no mail), not the
`Date:` header.

Delivery advances the owning account once, assigns IMAP UIDs per
mailbox and triggers normal push notifications. It fires no announce
trigger. The server assigns a `mock-email-<n>` id, skipping ids that
would conflict with scripted email creates. Reset removes the message.

Responses:
- 200 + `{ "ok": true, "email_id": "<id>", "account_id": "<id>",
  "state": "<owning account's post-delivery state token>",
  "uids": { "<mailbox_id>": <uid>, ... } }`.
- 400 + `{ "error": "malformed body", "detail": "..." }` for a
  shape error, a cross-account mailbox set or a bad timestamp.
- 404 + `{ "error": "unknownMailbox", "detail": "..." }`.

These input errors mint no id and leave the fixture unchanged.
