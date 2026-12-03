# How brokkr drives sæhrimnir

Distilled from plan 1 (`ratatoskr-service-harness.md`) and plan 3
(`ratatoskr-sync-orchestration.md`) in the brokkr repo. Source-of-truth
lives there; this file is a cheat sheet so the next person doesn't
have to read both ~800-line plans cold.

## Top-level shape

For a sync test, brokkr spawns two children, in order:

1. **sæhrimnir** (us) - the mock JMAP server. Writes a readiness
   sentinel when bound. Serves JMAP from a fixture. Exits on SIGTERM.
2. **harness binary** - `app --test-harness <script.lua>`, the
   ratatoskr-side runtime that hosts the Lua VM + `ServiceClient`
   userdata. Reads the mock's endpoint via env var, drives sync over
   JSON-RPC against the Service it spawns internally.

Brokkr never speaks JMAP or JSON-RPC. It only spawns, sets env,
watches sentinels and exit codes, and aggregates artefacts.

## Spawn lifecycle (`brokkr sync-smoke`)

```
brokkr sync-smoke <script.lua>
    │
    ├─ allocate .brokkr/ratatoskr/sync/<test>/run-N/
    │
    ├─ spawn sæhrimnir
    │     args: --fixture <fixtures_dir>/<name>.{toml,lua}
    │           --readiness-file <run_dir>/mock-ready
    │           [--<proto>-port 0]   (default; ephemeral)
    │           [--log-file ...]     (omitted - stderr is captured)
    │
    ├─ wait_for_sentinel(<run_dir>/mock-ready, backstop)
    │     ↳ Appeared | BackstopExpired
    │     on BackstopExpired: SIGKILL mock, preserve dir, fail
    │
    ├─ read sentinel content → parse per-protocol ports
    │     (one `<NAME> <port>` line per announced protocol; see
    │      "Readiness sentinel contract" for which names appear)
    │
    ├─ spawn harness binary
    │     env: RATATOSKR_TEST_JMAP_ENDPOINT=http://127.0.0.1:<jmap-port>
    │          RATATOSKR_TEST_IMAP_ENDPOINT=127.0.0.1:<imap-port>
    │          RATATOSKR_TEST_SMTP_ENDPOINT=127.0.0.1:<smtp-port>
    │          RATATOSKR_TEST_GRAPH_ENDPOINT=http://127.0.0.1:<graph-port>
    │          RATATOSKR_TEST_GMAIL_ENDPOINT=http://127.0.0.1:<gmail-port>
    │          RATATOSKR_TEST_CALDAV_ENDPOINT=http://127.0.0.1:<caldav-port>
    │          RATATOSKR_TEST_PEOPLE_ENDPOINT=http://127.0.0.1:<people-port>
    │          RATATOSKR_TEST_GCAL_ENDPOINT=http://127.0.0.1:<gcal-port>
    │          BROKKR_HARNESS_ARTEFACT_DIR=<run_dir>/harness
    │          BROKKR_TEST_BIN_DIR=<bin dir>
    │          BROKKR_MARKER_FIFO=<fifo path>     (sync-bench only)
    │
    ├─ wait for harness exit (sync, std::process::Command-level)
    │
    ├─ SIGTERM sæhrimnir
    ├─ wait for mock exit (~1s budget)
    ├─ SIGKILL if not exited
    │
    ├─ collect: harness exit, mock exit, mock/stderr.log,
    │           summary.json (sync-bench), marker FIFO spans
    │
    └─ on failure: snapshot_proc both PIDs (writes
                   harness/proc-{status,wchan,syscall,stack}.txt and
                   mock/proc-{status,wchan,syscall,stack}.txt),
                   preserve run dir
```

The eight env-var names are each configurable via
`[ratatoskr] test_endpoint_env_<proto>` in ratatoskr's brokkr.toml.
Plan 3 wires whatever names are configured; we don't hardcode them.

## Readiness sentinel contract

- **Path:** brokkr supplies via `--readiness-file <PATH>`. We don't
  pick the location.
- **Trigger:** atomic write the moment the TCP listener is bound.
  Write-temp-then-rename, so a reader can't catch us mid-write with
  an empty file.
- **Content:** one line per protocol, each `<NAME> <port>\n`, with
  `<NAME>` upper-case: `JMAP`, `IMAP`, `SMTP`, `GRAPH`, `GMAIL`,
  `CALDAV`, `CARDDAV`, `PEOPLE`, `GCAL`. Each of those lines is
  always present (we bind every listener, even when the test only
  cares about one). Brokkr's
  `wait_for_sentinel` doesn't parse the content (it's
  presence-only); plan-3-side code reads the file and picks the
  port for the protocol it cares about.

  EWS is the one bound listener with NO sentinel line. The
  harness-side reader maps each line onto a protocol it knows and
  rejects a name it does not, so announcing `EWS` fails the whole
  run before the test process starts. Harness runs reach the EWS
  surface through its co-mount on the Graph listener instead; the
  dedicated `--ews-port` listener is for direct/manual use. Restore
  the line only in lockstep with brokkr learning the name.

  `IMAPS <port>` is the one CONDITIONAL line: the implicit-TLS IMAP
  listener is bound, and announced, only when the spawner passes
  `--imaps-port <PORT>` (`0` = ephemeral). A spawner that does not
  pass the flag never sees the name, so the reader's unknown-name
  rejection cannot trip on it; a spawner that does must know the
  name. The plain `IMAP` listener offers STARTTLS regardless.
- **TLS certificate:** every TLS-capable listener (SMTP and IMAP
  STARTTLS, the implicit-TLS IMAP port) serves one self-signed
  certificate generated fresh per process, with subject alt names
  `localhost`, `saehrimnir.test` and IP `127.0.0.1`. Its PEM is
  written atomically to `tls-cert.pem` beside the readiness file
  (`--tls-cert-out <PATH>` moves it) BEFORE the sentinel, so once the
  sentinel exists the cert does too. A client trusts the mock by
  adding that file as a root certificate (a self-signed leaf is
  accepted as an explicit trust anchor by OpenSSL / native-tls and
  rustls alike) and connecting to `127.0.0.1`; turning verification
  off also works. Cert generation or the write failing is fatal at
  startup.
- **Brokkr's watcher:** polls the path until it appears or a backstop
  fires. Returns `Appeared` or `BackstopExpired` as first-class
  outcomes. No inotify; polling is fine.
  Source: brokkr's `src/ratatoskr/process.rs`, `wait_for_sentinel`.

## Env vars we are invoked with

**None mandated by brokkr.** All inputs come via CLI flags:
`--fixture`, `--port`, `--readiness-file`, `--log-file`,
`--request-log-file` / `--no-request-log`, `--imaps-port`,
`--tls-cert-out` (`sæhrimnir --help` is the full list). We should not
read environment for fixture data - keeps the CLI the single source
of truth and makes manual `brokkr mock-serve` invocations debuggable.

(The harness binary, separately, gets `RATATOSKR_TEST_*_ENDPOINT`
env vars. That's plan 1's surface, not ours.)

## Lifecycle / signals

- **SIGTERM** on success → graceful shutdown within 1s.
  Plan 2 acceptance #6 mandates this. In-flight requests should drain
  if they fit in the budget; otherwise drop the listener and exit.
- **SIGKILL** on backstop expiry → no cleanup possible; brokkr
  preserves whatever artefacts already exist.
- **No restart** within a run. One spawn, one teardown.

## brokkr.toml fields plan 3 introduces

Lives in **ratatoskr's** brokkr.toml, not ours:

```toml
[ratatoskr]
mock_server_binary = "../sæhrimnir/target/release/sæhrimnir"
fixtures_dir = "../sæhrimnir/fixtures"
test_endpoint_env_jmap = "RATATOSKR_TEST_JMAP_ENDPOINT"
test_endpoint_env_imap = "RATATOSKR_TEST_IMAP_ENDPOINT"   # v1+
sync_script_dir = "crates/app/tests/sync-harness"
```

Implications for us:

- Brokkr builds us on demand via `cargo_build` from our project root -
  same model as `brokkr serve` for nidhogg.
- Fixture file paths resolve at `<fixtures_dir>/<name>.toml`. The
  fixture's `name = "..."` field is informational; the filename is
  what brokkr passes to `--fixture`.
- Endpoint env-var name is configurable; we don't bake one in.

Our own `brokkr.toml` is a separate file: `project = "sæhrimnir"`
plus a `[[check]]` sweep so `brokkr check` works inside this repo.

## Artefacts brokkr collects from us

Per-run, under `.brokkr/ratatoskr/sync/<test>/run-N/mock/`. Brokkr
writes everything in this subdir; we don't see it. Plan 3 mirrors
plan 1's `harness/` subdir for symmetry, so the four-file `/proc`
snapshot from brokkr's `snapshot_proc` doesn't collide between the
two children.

- `mock/stderr.log` - our stderr, captured verbatim. Default log
  channel.
- `mock/proc-{status,wchan,syscall,stack}.txt` - `/proc/<our-pid>/`
  snapshot taken at failure-declaration time by brokkr's
  `snapshot_proc`. Same four-file shape the harness side uses.
- `mock/outcome.toml` - our exit code, signal, wait time, fixture
  name. Brokkr writes.

Our own outputs go to wherever the CLI flags point:

- `--readiness-file` → `<run_dir>/mock-ready`
- `--log-file` → optional; if omitted, our stderr is what brokkr
  captures into `mock/stderr.log`. If set explicitly, we write to
  the configured path AND brokkr still captures stderr (which will
  be empty or near-empty in that case).
- `requests.jsonl` → written by default beside the readiness file,
  so it lands in whatever artefact dir the spawner put the sentinel
  in (ratatoskr's in-tree harness passes `<artefact>/mock/readiness`,
  making it `<artefact>/mock/requests.jsonl`). The request log
  streamed line by line, plus one status line per HTTP response, so
  a failed or killed run shows which URL a protocol 404d.
  `--request-log-file <PATH>` moves it, `--no-request-log` turns it
  off. Shape in `reference/request-log.md`.
- `tls-cert.pem` → the TLS certificate, beside the readiness file by
  default (see "Readiness sentinel contract"); `--tls-cert-out
  <PATH>` moves it.

We do not write into the harness binary's artefact dir
(`BROKKR_HARNESS_ARTEFACT_DIR`, which lives at
`<run_dir>/harness/`); that's plan 1's surface.

## What brokkr does NOT do

- Speak JMAP. Doesn't know which method calls happen.
- Speak JSON-RPC. Doesn't see the harness ↔ Service wire.
- Validate fixture content. We do that at startup; brokkr just runs
  us and reports our exit code.
- Inject account credentials. The Lua script seeds the test account
  via a `TestSeedAccount` RequestParams variant on the Service.
- Restart us if we crash. One spawn per run.

## Implications for sæhrimnir's design

- **Atomic sentinel write.** A reader can `read()` the file the
  moment we create it. Write to a temp file first, then rename.
  `tokio::fs::rename` (or `std::fs::rename`) on the same filesystem
  is atomic.
- **Stderr is the log channel by default.** Brokkr captures it
  verbatim. `--log-file` redirects only when the caller wants file
  form.
- **Fast SIGTERM handling.** `tokio::signal::ctrl_c` (which also
  catches SIGTERM via `tokio::signal::unix`) plus a graceful drain
  with a hard 1s budget. After the budget, drop the listener and
  return.
- **No state to preserve.** Stateless service; determinism comes
  from the fixture, not from anything we write.
- **Byte-stable responses.** Same fixture in → same bytes out. A
  failure-triage tool should be able to diff two runs byte-for-byte.

## Test / admin control plane

Tests-only routes mounted on the JMAP HTTP listener (the JMAP port
from the sentinel). Sæhrimnir is a test-only binary, so no auth or
feature gate guards these. All routes are scoped under `/test/`.

- `GET /test/smtp/submissions` - JSON array of captured SMTP
  submissions (parsed projection, see
  `reference/ratatoskr-smtp-surface.md`).
- `DELETE /test/smtp/submissions` -> 204; clears the SMTP log.
- `GET /test/requests` - JSON array of the retained protocol-level
  dispatch events across every listener, in arrival order (a
  capped ring; see `reference/request-log.md`). Each entry is
  `{ protocol, command, received_at, detail }`:
  - `protocol`: lowercase listener tag; `reference/request-log.md`
    lists every tag.
  - `command`: the protocol-native verb. JMAP method name (e.g.
    `"Mailbox/get"`), IMAP keyword (`"CAPABILITY"`, `"UID FETCH"`
    - `UID` sub-commands are recorded as `"UID <SUB>"`), SMTP verb
    (`"EHLO"`, `"MAIL"`, ...), or for HTTP-based protocols the
    request `METHOD path` with the query string stripped.
  - `received_at`: wall-clock RFC 3339 UTC timestamp with exactly
    nine fractional digits (`2026-01-15T10:00:00.100000000Z`), so
    the strings sort as text in time order. The same form is used by
    the `requests.jsonl` sink lines and `GET /test/smtp/submissions`.
    The only
    non-deterministic field saehrimnir emits anywhere; tests
    asserting on byte-stable JSON should ignore it.
  - `detail`: free-form JSON object with protocol-specific extras
    (JMAP `call_id`, IMAP `tag` + `args`, SMTP `args`, HTTP
    `query`).
- `DELETE /test/requests` -> 204; clears the request log.
- `GET /test/requests?stable=true` -> same array, but each entry
  drops `received_at` so the rendered JSON is byte-deterministic
  across runs. Useful for snapshot-style assertions; without
  `?stable=true` the response carries the wall-clock timestamp.
- `GET /test/snapshot-state` -> JSON projection of the fixture's
  current mutable state across every resource family:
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
  `acls` is the live shared-folder grant set - mutable, since the
  change script can grant / revoke mid-run. `public_folders` is the
  org-wide tree (immutable in v0), included so a fixture staging
  personal + shared + public resources is readable in one call.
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
- `GET /test/push/jmap` / `GET /test/push/graph` -> what the push
  hub emitted: JMAP `StateChange` frames, and Graph change
  notifications as `{ "notification_url", "namespace", "body" }`.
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
  subscription could simply be missing); this route does.
- `GET /test/latency` -> JSON object keyed by protocol tag (or
  `"global"`); values are milliseconds. Empty `{}` when no knob
  is set (the default).
- `POST /test/latency` body: `{"global_ms": N, "per_protocol":
  {"graph": M, ...}}`. Either field optional; setting a value to
  `0` clears that key. Returns 200 + the post-update snapshot.
  Each protocol's dispatch entry sleeps for
  `global + per_protocol[<tag>]` ms before doing real work, so a
  harness can simulate slow links for sync benchmarks. Cleared by
  `POST /test/fixture/reset`.

  The `"attachment"` tag is special: it fires once before serving
  attachment bytes on every protocol that exposes a per-attachment
  fetch endpoint - JMAP `/jmap/download/...`, Gmail
  `/messages/{id}/attachments/{aid}`, Graph
  `/messages/{id}/attachments/{aid}` (both the JSON-with-bytes and
  the `/$value` raw-bytes variants), and IMAP `FETCH BODY[N]` for
  `N >= 2` (the attachment-part path; `BODY[1]` is the text body
  and is not gated). Stacks with the per-protocol sleep, so e.g.
  `{"per_protocol": {"attachment": 2000}}` adds 2s to every
  attachment fetch regardless of protocol. Lets a harness race a
  SIGINT against an in-flight prefetch without flake.

  Per-attachment overrides keyed by blob_id stack on top:
  `{"per_protocol": {"attachment:blob-att-001": 2000}}` adds 2s
  to the sleep that fires when that one blob is served, leaving
  the others at the base `attachment` value (default 0). The
  blob_id is the canonical id across all four protocols (JMAP
  blobId, Gmail attachmentId, Graph attachment id, and the
  fixture-side `[[email.attachment]] blob_id` IMAP looks up via
  `BODY[N]` -> `attachments[N-2]`).
- `POST /test/jmap/fail-open` -> arm the forced JMAP session-open
  failure knob so a consumer's account-open / reopen attempt fails.
  Body (all fields optional): `{"count": N, "sticky": false,
  "status": 503, "message": "..."}`. `count` fails the next N
  consecutive session opens then auto-clears (default 3, which
  matches bifrost's reopen budget); `sticky: true` fails every open
  until cleared and overrides `count`; `status` is the HTTP code
  returned on a forced failure (default 503, constrained to
  400..=599); `message` is the error detail. An empty body / `{}`
  arms `count = 3` at status 503; `count = 0` clears. Returns 200 +
  `{"remaining": <null|"sticky"|N>}`. The `session` handler
  (`GET /jmap/session`, the resource bifrost's `factory.open`
  fetches) consumes one attempt from the knob before serving, so
  each open attempt while armed fails with the chosen status and a
  JMAP-shaped `urn:ietf:params:jmap:error:serverUnavailable` body.
  This is the connection-establishment analogue of
  `POST /test/oauth/invalidate`: a token error surfaces as a 401 the
  client treats as auth, and a method-level Lua override never
  reaches the open path, so neither exercises the reopen-budget-
  exhaustion path; this knob does. Cleared by
  `DELETE /test/jmap/fail-open` (204) and by
  `POST /test/fixture/reset`.
- `GET /test/fixture/identity` -> 200 +
  `{ "name": <fixture name>, "path": <absolute path|null>,
  "sha256": <lowercase hex> }` for the fixture source this process
  was launched with.

  The digest is over the SOURCE BYTES as read off disk - before
  parsing, before normalisation - so a consumer reproduces it with
  plain `sha256sum <file>`, no shared code and no dependency on this
  crate. `path` is absolute, resolved against the SERVER process's
  cwd (never a compile-time manifest dir: sæhrimnir is a nested
  workspace and brokkr spawns the binary from a parent checkout), and
  is diagnostic only. `sha256` is the empty string for a fixture that
  never went through a loader, which a consumer should read as
  "cannot verify".

  The route exists for drift detection across a repo boundary. A
  consumer keeping its own copy of a fixture file (bifrost currently
  keeps a byte-identical `gmail-incremental.lua`) has nothing
  enforcing that the two copies stay in step, so the gate can quietly
  drift into proving something else. Hashing its own copy and
  comparing at setup turns that into a loud failure.

  Deliberately one-directional and fixture-agnostic: sæhrimnir
  publishes, and never reaches across the boundary to look at a
  consumer's copy or to decide that a mismatch matters. Whether to
  check is the consumer's call. The value survives
  `POST /test/fixture/reset`.
- `POST /test/fixture/reset` -> 204; reset in-process mutable
  state to the post-load baseline. The route is the source of
  truth on what "reset" means; the handler in
  `src/test_admin.rs::reset_fixture` defers to this section. v0
  reset clears:
  - the SMTP submission log,
  - the cross-protocol request log (everything `GET /test/requests`
    would otherwise return - including the OAuth-mint envelopes
    for tokens about to be dropped),
  - the OAuth token store (every access + refresh token is
    unregistered, the revoked-refresh set is emptied and the token
    counter rewinds; a bearer-enforced call presenting a dropped
    access token 401s, while a refresh grant presenting a dropped
    refresh token takes the token endpoint's permissive
    unknown-refresh fallback and mints for the primary account). The
    counter rewind is what makes the token strings replay byte for
    byte, and it means a post-reset mint can register a pre-reset
    string again, possibly for a different account. A consumer must
    therefore discard every credential it holds - access and refresh
    tokens and any pending retry carrying one - before the next run,
    and reconnect an IMAP / SMTP session that needs fresh
    authentication (see below),
  - the Lua dispatcher's per-(protocol, command) `call_index`
    counters when a dispatcher is attached (so a scenario
    asserting `req.call_index == 1` after reset gets a clean
    window).

  Reset additionally rewinds the fixture image itself to the
  post-load baseline (cloned once at startup into
  `SharedHandles::baseline`), zeros the `change_cursor`, drops
  every entry from the latency knob, disarms the
  `/test/jmap/fail-open` session-open failure knob, and drops every
  cloud upload session and uploaded file (OneDrive, Google Drive).
  Unlike the token counter, the upload id counters do NOT rewind: an
  upload URL or file id from before the reset answers 404 rather than
  reaching one minted after it, so upload ids are not byte-identical
  across an in-process reset. A harness can re-run
  the same `change(...)` script in one process by hitting reset
  between runs; the fixture is back to its pristine post-load
  shape and step-1 applies again.

  Every IMAP session that had a mailbox selected before the reset
  is closed with `* BYE` on its next command, and an idling one at
  once (the reset wakes every IDLE waiter). The rewind restores the
  baseline UIDVALIDITYs, so it is not an incarnation change a
  reconnecting client can detect: quiesce the consumer, clear its
  sync state, reset, then resume it. See
  `reference/ratatoskr-imap-surface.md` § "UID-space reset".

  Push state: reset drops every push registration except live
  connections - Gmail watches and push endpoints, the Pub/Sub sink,
  Graph and EWS subscriptions (with queued EWS events) and the
  `/test/push/*` logs all go; connected JMAP WebSockets and IMAP
  IDLE waiters stay registered. Reset itself pushes nothing (no
  JMAP `StateChange`, Pub/Sub message, Graph notification or EWS
  event): per-account state tokens rewind with the image to their
  baseline values, which a consumer may already have seen, so any
  push would name a token that no longer means what it did.
  Reset also does not cancel or fence a push already emitted or in
  flight. Quiescing therefore means: no step, `/test/email`,
  `/test/gmail/pubsub/*` or other admin request and no consumer
  request in flight, and pending push deliveries landed or
  discarded, before the reset.

  A connection that authenticated before the reset keeps the
  account it bound, including an IMAP or SMTP session bound through
  an XOAUTH2 / OAUTHBEARER bearer the reset then dropped. Those
  listeners never enforce credentials, and the baseline declares
  the same accounts, so the binding stays valid; a selected IMAP
  session is closed by the `* BYE` above regardless.
- `POST /test/fixture/step` -> apply the cursor's current step
  from the Lua-authored change script. Body is JSON; both `{}`
  and an empty body are valid. An optional `{"expect": "step-id"}`
  guard verifies the cursor is on the named step; mismatch
  returns 409 without advancing.

  Steps are applied atomically: every op in the step accumulates
  into one `MutationDiff` routed through one `Fixture::mutate`
  call, so the change_log gains exactly one transition per step
  and protocol delta walks observe the step as a single unit.
  Per-op errors rewind any partial mutation; the cursor stays
  put.

  Response shapes:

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
    "applied": false}` when the cursor is past the script end.
  - 400 + standard error envelope for a malformed body.
  - 409 + `{"error": "expect mismatch", "cursor_step": "...",
    "expect": "..."}` when the body's `expect` doesn't match
    the cursor's current step.
  - 422 + `{"error": "step apply failed", "step": "...",
    "op_index": N, "kind": "...", "detail": "..."}` when an op
    rejects (unknown id, duplicate id, invalid patch, ...).
    The fixture is not mutated; the cursor does not advance.
- `POST /test/email` -> deliver one raw RFC 822 message on demand,
  with no authored change step. Body:
  ```text
  { "mailbox_ids": ["<id>", ...],   required, non-empty, no repeats,
                                    all in one account
    "raw": "<RFC 822 text>",        required
    "keywords": ["$seen", ...],     optional
    "received_at": "<RFC 3339>",    optional, strict
    "thread_id": "<id>" }           optional; when absent the message
                                    joins the thread its In-Reply-To /
                                    References name (subject must match),
                                    else its own id
  ```
  `raw` is a JSON string, so it carries text: binary parts must be
  MIME-encoded (base64 / quoted-printable), as they are on the wire
  anyway. The bytes are stored verbatim in the email's raw-bytes slot.
  The structured fields follow the shared raw-delivery projection in
  `reference/fixture-format.md`, including Cc, Bcc, Reply-To and the
  sent timestamp from Date when valid, exactly as the protocol
  raw-delivery paths (JMAP `Email/import`, Gmail `messages.send`, Graph raw-MIME
  create) do; what each protocol then shows of the raw bytes is the
  raw-bytes section of `reference/fixture-format.md` (MIME parts are
  not projected into structured attachments). With no `received_at`
  the message is stamped with the newest `received_at` in the whole
  fixture (or `2026-01-01T00:00:00Z` when it holds no mail), not the
  `Date:` header.

  The message is applied as a one-op `email_create` step through the
  same transaction `POST /test/fixture/step` uses: one transition on
  the owning account, IMAP UIDs assigned per mailbox, and the same
  push fan-out (JMAP StateChange, Gmail Pub/Sub, Graph webhook, IMAP
  IDLE, EWS). The change cursor does not move and no announce trigger
  fires. The id is minted `mock-email-<n>` and never reissued
  (minting skips any id a change script authored). Reset drops the
  message with the rest of the post-load drift.

  Responses:
  - 200 + `{ "ok": true, "email_id": "<id>", "account_id": "<id>",
    "state": "<owning account's post-delivery state token>",
    "uids": { "<mailbox_id>": <uid>, ... } }`.
  - 400 + `{ "error": "malformed body", "detail": "..." }` for a
    shape error, a cross-account mailbox set or a bad timestamp.
  - 404 + `{ "error": "unknownMailbox", "detail": "..." }`.
  A refused request mutates nothing and mints no id.

The request log is process-scoped: a fresh saehrimnir start is
always an empty log. The log is a 100k-entry drop-oldest ring
(see `reference/request-log.md`).

OAuth provider routes (also mounted on the JMAP listener):

- `POST /oauth/token` - issue an access + refresh token from an
  authorization-code or refresh-token grant. v0 doesn't validate
  client credentials.
- `GET /oauth/userinfo` - read `Authorization: Bearer <token>`,
  return the fixture account's identity claims, or 401 if the
  token is unknown.
- `POST /test/oauth/invalidate` - admin route, body
  `{"token": "..."}`; drops the token so subsequent requests 401.

Full surface details in `reference/ratatoskr-oauth-surface.md`. Bearer
enforcement on the HTTP protocol listeners is
opt-in via `[oauth] enforce = true` in the fixture; default keeps
the v0 "no auth" baseline.

## Things plan 3 hasn't decided yet

- **Mock build orchestration in brokkr.** Plan 3 says "same model as
  `brokkr serve` for nidhogg" but defers the implementation. For us,
  the practical effect: brokkr will run `cargo build --release` from
  our project root before invoking us. No feature sweeps required.
- **Per-protocol port flags in `brokkr mock-serve`.** We bind one
  listener per protocol on its own port - `--jmap-port`,
  `--imap-port`, `--smtp-port`, `--graph-port`, `--gmail-port` - and
  the sentinel reports each one on its own line. `brokkr mock-serve`
  just spawns us once with a fixture flag and reads whichever ports
  it cares about out of the sentinel.
- **Per-fixture run-dir keying.** Plan 3 currently keys on script
  name; fixture-as-path-component is deferred. Not our concern.

## What we should ignore

- Marker FIFOs, `BROKKR_MARKER_FIFO`, brokkr's sidecar - all
  unrelated to us. Those are concerns of the harness binary, not
  ours.
- Lua / dellingr / `ServiceClient`. Live entirely in ratatoskr's
  `app` crate. We don't depend on or know about them.

(Brokkr does take a one-shot `/proc` snapshot of us at failure time
via its standalone `snapshot_proc` primitive - written into the
`mock/proc-{status,wchan,syscall,stack}.txt` set - but it reads
from outside; we don't participate.)
