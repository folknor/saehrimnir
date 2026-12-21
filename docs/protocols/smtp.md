# Ratatoskr's SMTP client surface

The SMTP wire contract for the mock.

## Connection lifecycle

- The client connects with security mode `"tls"` (direct TLS),
  `"starttls"` (plain to upgrade) or `"none"` (plaintext).
- Server greeting line required before any commands. `lettre` parses
  any `220 ...` greeting; mock will emit
  `220 saehrimnir ESMTP ready\r\n`.
- The default SMTP listener serves plaintext plus STARTTLS, offered in the EHLO
  capability list until the upgrade. The certificate is the per-process
  self-signed one every TLS listener shares; a client either trusts the
  PEM the mock writes beside the readiness file or skips verification
  (see `docs/orchestration.md`). Set `smtp.implicit_tls = true` in the fixture to enable direct TLS.

## Authentication

- Three mechanisms attempted, gated on `config.auth_method`:
  XOAUTH2 (when `auth_method == "oauth2"`), otherwise PLAIN and LOGIN
  in that order. Source: `client.rs`.
- Every credential succeeds (no validation), but the SASL response is
  parsed and matched against the fixture's declared `[[account]]`s. A
  match binds the connection to that account; the resulting
  `Submission` is tagged with the resolved `account_id` (exposed via
  `GET /test/smtp/submissions`). An unrecognised credential (or no
  AUTH at all) leaves the submission on the primary account. Parsing
  rules:
  - **PLAIN**: base64 of `\0user\0pass`. `user` matched case-
    insensitively against `account.name`.
  - **LOGIN**: the single continuation line is treated as the
    username; the second `Password:` round-trip isn't modelled.
  - **XOAUTH2 / OAUTHBEARER**: scan the `\x01`-separated blob
    for `auth=Bearer <token>` (looked up in the OAuth
    `TokenStore` shared with the Google-family listeners); on
    no bearer match, fall back to the `user=` field. A token
    bound to an account the fixture does not declare is no match
    (`oauth::declared_account_for_token`, the rule every listener
    shares).
- Lua fixtures can inject AUTH-time failures via
  `on("smtp", "AUTH", fn)`. The hook fires after the SASL
  response is read but before the connection binds an account;
  `req.payload` carries the mechanism name so the script can
  reject selectively (e.g. fail XOAUTH2 while letting PLAIN
  pass). Returning `{ status = "535", message = "..." }`
  emits `535 ...\r\n` instead of `235 authentication accepted`
  and leaves the connection unauthenticated. The decoded SASL
  response itself is deliberately NOT exposed to callbacks
  (credentials).

## EHLO / capabilities

- Client sends EHLO with the configured hostname. `lettre` parses the
  capability list but ratatoskr's code does not actively probe any
  extension.
- Capabilities the mock advertises:
  - `SIZE 268435456` (256 MiB). The client parses the advertised
    limit and refuses, before DATA, any message larger than it. The
    mock never enforces it: it accepts the full DATA regardless.
  - `8BITMIME`.
  - `AUTH PLAIN LOGIN XOAUTH2` - the mechanisms the client tries.
    `AUTH OAUTHBEARER` is also accepted though not advertised.
  - `FUTURERELEASE 999999999 9999-12-31T23:59:59Z` advertises fixed
    interval and UTC date limits for scheduled-send tests. The mock
    records `HOLDFOR` or `HOLDUNTIL` in the submission's
    `from_params` as soon as DATA completes. The limits are advisory
    and the submission log is available immediately.
  - `STARTTLS` - before the upgrade only (see "Connection lifecycle").
- NOT advertised: `CHUNKING`, `BURL`, `DSN`, `PIPELINING`.

## Submission flow

Per outbound message the client sends:

1. Greeting (`220`) on connect.
2. EHLO from client, mock answers with the capability list.
3. AUTH `<mechanism>` `<base64-creds>` (mock returns `235 OK`).
4. MAIL FROM:`<sender@x>` (mock returns `250 OK`).
5. RCPT TO:`<r1@x>` repeated per recipient (mock returns `250 OK`).
6. DATA -> mock returns `354 send data` -> client streams the RFC
   822 message terminated by `\r\n.\r\n` -> mock returns `250 OK
   queued`.
7. QUIT -> mock returns `221 bye` and closes.

The client sends no RSET and one message per connection. The mock
also supports more: after DATA completes the envelope is cleared and the
same connection may run another `MAIL FROM` ... `DATA` transaction; each
becomes its own submission. `RSET` (`250`) clears the envelope and
`NOOP` answers `250`.

Recipients come from To, Cc, Bcc headers extracted client-side
(`client.rs`); the mock just sees them as RCPT TO commands.

## Response codes the mock has to emit

The `lettre` parser is strict on the leading numeric code; everything
after the code is informational. Codes ratatoskr's path needs:

- `220` connection greeting.
- `250` EHLO and per-step success.
- `235` AUTH success.
- `354` DATA prompt.
- `221` QUIT goodbye.

The mock emits `500` (unknown or empty command), `501`, `502`
(`VRFY` / `EXPN` / `HELP`) and `503` on protocol violations (`501` for a refused path or
parameter, see "What the mock must capture").

A command line containing invalid UTF-8 gets `501 command line is not valid
UTF-8`. The server logs `INVALID_COMMAND` with `detail.reason` set to
`invalid_utf8` and omits the input bytes from the log and reply. It keeps
the session open and leaves the current envelope intact.

An AUTH continuation containing invalid UTF-8 after a `334` challenge gets
`501 AUTH response is not valid UTF-8`. The session stays open. The request
log records the AUTH command with its mechanism and skips the continuation.

## Fault injection (Lua hooks)

Lua fixtures register `on("smtp", <command>, fn)` for `AUTH`, `MAIL`,
`RCPT`, `DATA` and `DATA_END`. `DATA` fires before the `354` prompt,
with nothing read; `DATA_END` fires after the payload's terminating
`.` and before the final reply, the one point where a client has
handed the message over but cannot yet know whether it was taken.
`DATA_END`'s `req.payload` is the message's `Message-ID` without angle
brackets (empty when it has none); `req.call_index` counts attempts, so
a script can fault a first send and let a resend through.

A callback returns one of:

- `nil`: the default response.
- `{ status = "<code>", message = "..." }`: reply `<code> <message>`
  instead (a non-numeric status becomes `550`). At `DATA_END` the
  submission is logged iff the code is 2xx, so what the client is told
  and what `GET /test/smtp/submissions` holds never disagree.
- `{ action = "drop", record = <bool> }`: send nothing and close the
  connection. At `DATA_END` this is the ambiguous ending:
  `record = true` (the default) logs the submission, so the message
  counts as received; `record = false` loses it. At the earlier hooks
  nothing was read, so nothing is logged whatever `record` says.

A callback execution failure or malformed return (such as an unknown
`action` or a non-boolean `record` on a drop) returns `454` at `AUTH`
or `451` at the other hooks. At `DATA_END` the attempt is refused and
no submission is accepted. See [Lua callback execution failures](../fixture-format.md#lua-callback-execution-failures).

A stalled final reply is `wait(ms)` inside the `DATA_END` callback,
before it returns: the reply (or the drop) goes out after the delay, so
a client with a shorter deadline gives up first and sees the same
ambiguity. `wait` blocks the Lua dispatcher for its duration (see the
fixture-format reference), so other connections' hooks queue behind it.

## What the mock must capture

For tests to verify:

- Sender and recipient addresses, as `from` and `recipients`: the
  mailbox each `MAIL FROM` / `RCPT TO` path names, spelled as sent
  (quoting, escapes, case and UTF-8 kept, nothing canonicalised) but
  without the path's angle brackets, its obsolete source route
  (`<@a,@b:user@x>` is captured as `user@x`) or its extension
  parameters. `MAIL FROM:<x@y> SIZE=5` is captured as `from: "x@y"`;
  the null reverse path `MAIL FROM:<>` as `from: ""` (a mailbox is never
  empty, so `""` means that and only that, the spelling RFC 8621 gives
  a JMAP envelope's null reverse path); the domainless
  `RCPT TO:<Postmaster>` as `"Postmaster"`, spelled as sent.
- The argument grammar is RFC 5321 4.1.2 / 4.1.3, parsed component by
  component, separators included (`src/smtp_path.rs` for the path; the
  `Mailbox` inside it is the one mailbox grammar in `src/addr_spec.rs`
  that JMAP identity coverage, the JMAP envelope angle-bracket check and
  fixture account names also parse with): the path starts
  right after the colon (`MAIL FROM:<x@y>`, no space), and each
  parameter is preceded by exactly one space; trailing spaces and tabs
  at the end of the line are tolerated. The client under test emits
  exactly this form, so anything looser would only hide a regression in
  it. An argument that reaches the parser (the command is in sequence
  and no Lua hook replied in its place) and is refused gets
  `501 malformed MAIL FROM path: <reason>` (or `RCPT TO`) for its path,
  `501 malformed MAIL FROM extension parameter: <reason>` for a
  parameter, and neither changes the envelope. The reason is fixed
  ASCII text; nothing from the client is echoed. Refused paths include a path without angle
  brackets, an empty forward path `RCPT TO:<>`, text directly after the
  closing `>`, and a mailbox, route or address literal the grammar does
  not produce (IPv4 and IPv6 literals by RFC 5321's own grammar, not a
  platform address parser). Refused parameters: a keyword that is not
  RFC 5321 `esmtp-keyword` (letters, digits, `-`, not leading), and a
  value that is empty (`KEY=`) or holds `=`, an ASCII space or an ASCII
  control character. Deliberately lenient: a non-ASCII character counts as a
  letter in a local part, a domain label and a parameter value
  (RFC 6531; `SMTPUTF8` is not advertised or required, and IDNA
  validity is not checked), and a general address literal's tag is not
  checked against the IANA registry.
- What a Lua `MAIL` / `RCPT` hook sees in `req.payload` is not this
  capture: it is the whole argument after the colon, trimmed, angle
  brackets and parameters included (`<x@y> SIZE=5`), because the hook
  fires before the argument is parsed, so a script can fault a
  malformed path too. (A line whose verb is not followed by exactly one
  space and `FROM:` / `TO:` is refused before any hook.) The request log's `detail.args` is likewise the raw line
  tail (see `docs/request-log.md`).
- Extension parameters: `MAIL FROM` params land in
  `Submission::from_params` (BTreeMap, keys upper-cased: `SIZE`,
  `BODY`, `ENVID`, `RET`, ...); `RCPT TO` params land in
  `Submission::rcpt_params` parallel to `recipients` (one BTreeMap
  per recipient with `NOTIFY`, `ORCPT`, ...). Bare flags without `=`
  are stored with empty string values. Unknown keywords are accepted
  silently; a malformed parameter is refused as above.
- Raw message bytes between DATA and the terminator (the full RFC
  822 message). `Submission::parse_mime()` projects these into a
  flat `ParsedSubmission { subject, text_bodies, html_bodies,
  attachments }` so tests can assert without re-implementing a
  parser.
- Per-connection: the AUTH mechanism (`auth_mechanism`), the bound
  `account_id`, and `received_at`; ordering across submissions is
  `seq`.

Captured submissions are exposed to harness scripts over the JMAP
HTTP listener as a test-only route:

- `GET /test/smtp/submissions` -> JSON array of submissions in
  acceptance order. Each entry carries `seq` (see "Submission spool"),
  the connection-level fields (`from`, `recipients`, `from_params`,
  `rcpt_params`, `auth_mechanism`, `account_id`, `received_at`,
  `raw_size`, `sent_email_id` - see "Filing into Sent" below) plus an
  optional `parsed` object derived from `Submission::parse_mime()`
  (`subject`, `text_body_count`, `html_body_count`, `headers` as
  `{name, value}` in document order, and an `attachments` array of
  `{filename, content_type, size, sha256, content_id}`, where `size`
  and `sha256` are both over the transfer-decoded bytes, best-effort
  decoding of a malformed encoding included). Raw message bytes are
  not serialized here; the spool's `.eml` carries them.
- `DELETE /test/smtp/submissions` -> `204 No Content`; clears the
  log so tests can assert "no other submission landed in this
  window" without restarting the binary. It does not reset `seq` and
  does not touch the spool.

Process-scoped: a fresh sæhrimnir start is always an empty log.
No auth or feature gate guards the route. `sent_email_id` names the Sent copy as filed; a later
`POST /test/fixture/reset` may already have removed it.

## Submission spool

For consumers that can read files but cannot make HTTP calls, every
logged submission (the set the route holds: the default `250`, a 2xx
`DATA_END` reply override, a `DATA_END` drop with `record = true`) is
also written to disk:

- `<dir>/<n>.eml` - the captured octets, byte for byte (see "Wire
  format strictness" for what capture keeps).
- `<dir>/<n>.json` - the same object `GET /test/smtp/submissions`
  serves for it (one projection, `SubmissionJson`).

`<n>` is the submission's `seq`: its 1-based acceptance order,
zero-padded to at least four digits (`0001`, ..., `9999`, `10000`),
never reused in the process - not by `DELETE /test/smtp/submissions`,
not by `POST /test/fixture/reset`, neither of which removes files.

Publication: `<n>.json` then `<n>.eml`, each written to a hidden temp
name (`.<n>.json.tmp`) and renamed into place, both before the final
reply goes out (or, for a recorded drop, before the close). An `.eml`
present therefore means its pair is complete, and when capture
succeeded (its `SUBMISSION` row names a `file`) a client told its send
succeeded can read its pair at once. Publication can be out of
order across concurrent connections: `0002` may appear before `0001`,
and a `250` promises only its own transaction's pair. A reader
enumerates the `.eml` files present, sorts numerically when order
matters, and identifies the message it asserts on by content
(Message-ID, recipients), never by position.

Location: `smtp/` beside the readiness file by default;
`--smtp-spool-dir <PATH>` moves it, `--no-smtp-spool` disables it, and
an unbound SMTP listener (`--listeners`) has none. At startup, before
the readiness sentinel, the spool claims its directory: it creates it
and removes every entry matching its own name grammar
(`<digits>.eml`, `<digits>.json`, `.<digits>.{eml,json}.tmp`, four or
more digits), leaving other files alone. So when the claim succeeded (the
startup `SPOOL` row carries no `error`) no pair from an earlier run is
visible once readiness exists; a claim that fails partway leaves the
directory in an unknown state and the spool off. Any other output (the
readiness file, the TLS cert, the request log, a symlink followed to
where it leads) on a spool name inside the spool directory is refused
at startup, before anything is written.

The spool is a best-effort mirror: it never changes an SMTP outcome.
A directory that cannot be created or cleaned turns it off (reported
on stderr); a failed write is reported on stderr and the reply is
unchanged. Both are recorded in the request log, so a filesystem-only
consumer reading `requests.jsonl` (which must itself be on and
writable) can tell "nothing accepted" from "accepted, not captured":

- one `smtp` `SPOOL` row at startup, before readiness: `{ dir }`,
  `{ dir, error }` (spool off) or `{ disabled: true }`;
- every fully received DATA payload gets an `attempt` number on its
  `DATA_END` row and exactly one terminal `SUBMISSION` row:
  `{ attempt, outcome }` with `outcome` `"accepted"`, `"refused"`
  (plus `code`) or `"dropped"` (`record = false`); an accepted one adds
  `seq` and one of `file` (the stem, `"0001"`), `spool_error`, or
  `spool: "off"`. The accepted row is written in the same step as the
  files, after them; the others before their reply or close. A missing
  terminal row means unknown (still in flight, or the process died),
  never refused.

A scripted 2xx reply at the earlier `DATA` hook is not a submission:
nothing was read, so nothing is logged or spooled.

## Filing into Sent (opt-in)

By default a submission is captured and filed in no mailbox. A fixture
setting `[smtp] file_sent = true` (Lua `smtp({ file_sent = true })`)
stages a provider that files its own Sent copy, as Gmail and Exchange
do, so a client that leaves Sent filing to the provider can find the
message after an ambiguous ending. Every submission that is logged -
the default `250`, a 2xx reply override, and a `DATA_END` drop with
`record = true` - is also stored as one email:

- in the `role = "sent"` mailbox of the account the connection's
  `AUTH` bound (the submission's `account_id`);
- byte for byte: the captured octets (dot-stuffing reversed) are
  projected by the same raw-delivery path as `POST /test/email`, so
  IMAP `BODY[]`, the JMAP blob, Graph `$value` and Gmail `raw` serve
  them unchanged;
- keyword `$seen`, `received_at` the fixture's delivery anchor, threaded
  by the server through `In-Reply-To` / `References`;
- as one `email_create` transition with the usual push fan-out, so
  every protocol's change feed and IDLE observe it.

Nothing is filed for a connection that never `AUTH`-ed (there is no
sender whose Sent it belongs in) or an account without a Sent mailbox;
`sent_email_id` is then `null`. A refused reply or `record = false`
drop logs nothing and files nothing.

## Out of scope

- Direct TLS (STARTTLS only).
- CHUNKING / BDAT: the client uses DATA.
- DSN: NOTIFY / ORCPT are captured but the mock never emits a DSN.
- SIZE enforcement: `SIZE=` is captured, never checked.
- PIPELINING.
- VRFY / EXPN / HELP (`502`).

## Wire format strictness

- Line endings: CRLF. `lettre` enforces it on send; mock must emit
  it on every reply.
- Casing: SMTP verbs are case-insensitive. Local parts in addresses
  are technically case-sensitive but in practice we just round-trip
  the bytes the client sends.
- A multi-line reply uses `<code>-text` for each line except the
  last, which uses `<code> text`. The EHLO reply is the only
  multi-line response.
- DATA terminator: a line containing only `.\r\n` ends the message
  (`.\n` is accepted leniently). Capture is octet-exact: every byte of
  the payload is kept as sent - each line's own ending, bare CR, bare
  LF, non-UTF-8 - except that every line that is not the terminator and
  starts with `.` loses that one leading `.` (RFC 5321 4.5.2; the
  terminator is recognised first, so `..\r\n` is a data line holding
  one dot). A peer that closes before the terminator has submitted
  nothing: no `DATA_END` row, no attempt, no submission.

## Fixture controls

In `[smtp]`, set `implicit_tls = true` to negotiate TLS before the
server greeting. Use `--smtp-port 465` or `--smtp-port 0` for an
ephemeral port, and add `--tls-san` with the hostname the client
verifies. The port alone does not select the TLS mode.

Set `ehlo_greeting` to override the first EHLO reply line's text.
Set `ehlo_capabilities` to replace the advertised extensions with an
ordered list, including an empty list for a single-line EHLO reply.
With either override, HELO replies with just the greeting text.
The advertisement is literal, independent of TLS state, command
support and message limits.

An optional `[smtp.post_auth_ehlo]` rule replaces handling for the
case-insensitive verbs in `commands`. After successful AUTH followed
by EHLO, the server sends the ordered `replies` in one flush and closes
the connection if `disconnect = true` (default false). Each reply is
a complete SMTP status line without its line ending. Before the
sequence, a matching verb uses the optional single `before` reply
or normal command handling when omitted. A matching override bypasses
normal command handling, with RSET still clearing the envelope when
the connection stays open.

`fixtures/altibox.toml` combines implicit TLS, a literal EHLO
advertisement and a rule for NOOP and RSET. Both verbs reply with
`250 2.0.0 Ok` before the sequence. After it, both send that reply
followed by `421 4.7.0 alti-v7-smtp3.altibox.no Error: too many errors`
and disconnect. QUIT and message submission still work.
