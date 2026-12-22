# SMTP

Point the client at the SMTP address in the [readiness file](../orchestration.md).
The server captures submissions locally. By default it neither delivers to
recipients nor files a Sent copy. To check what arrived, use
`GET /test/smtp/submissions` on the JMAP listener or read the
[submission spool](#submission-spool).

## Send a message

The server greets with `220 saehrimnir ESMTP ready`. Here is a minimal
plaintext transaction. Send each line with CRLF and wait for each
command's reply. After `DATA`, wait for `354` before sending headers,
the blank line, body and final dot.

```text
EHLO client.test
MAIL FROM:<sender@example.com> SIZE=100
RCPT TO:<reader@example.com>
DATA
From: sender@example.com
To: reader@example.com
Message-ID: <one@example.com>
Subject: Test

Hello
.
QUIT
```

Expect `250` for EHLO, MAIL and each RCPT, `250 OK queued` after the
terminator and `221 saehrimnir bye` on QUIT. The captured sender is
`sender@example.com`, `from_params` is `{"SIZE":"100"}` and the single
recipient comes from RCPT, independently of the To header.

- Verbs are case-insensitive. MAIL requires EHLO or HELO, RCPT requires
  MAIL, and DATA requires MAIL and at least one RCPT. A sequence error
  gets `503`.
- A successful new MAIL replaces the envelope, clearing old recipients.
  EHLO, HELO, RSET (`250`) and completing DATA also clear the envelope.
  You can send another message on the same connection. NOOP returns
  `250` without changing it.
- Unknown and empty commands get `500`. VRFY, EXPN and HELP get `502`.

## TLS and capabilities

The default listener starts in plaintext. Send STARTTLS after EHLO,
wait for `220 Ready to start TLS`, negotiate TLS and send EHLO again
before MAIL. Authenticate after the upgrade. A second STARTTLS gets
`503`. The upgrade clears the greeting, envelope and AUTH mechanism
and resets the account to the fixture primary. To submit as another
account, select it with AUTH over TLS.

Trust the self-signed PEM beside the readiness file. For TLS before
the greeting, set [`smtp.implicit_tls`](#fixture-controls).

By default HELO and EHLO both return a multiline reply. The first line
is `250-saehrimnir greets you`. Extensions follow in this order, with
`250-` on continuation lines and `250 ` on the last.

| Extension | Behaviour |
|---|---|
| `SIZE 268435456` | Advisory 256 MiB. The server buffers the message and never checks the declared size. |
| `8BITMIME` | DATA preserves non-UTF-8 bytes. |
| `FUTURERELEASE 999999999 9999-12-31T23:59:59Z` | Captures HOLDFOR or HOLDUNTIL in `from_params` immediately. No scheduling or limit checks. |
| `STARTTLS` | Only before TLS. |
| `AUTH PLAIN LOGIN XOAUTH2` | OAUTHBEARER also works. |

CHUNKING / BDAT, BURL, DSN and PIPELINING are outside the advertised
set. Use DATA for the body. NOTIFY and ORCPT are captured but the mock
never emits a DSN.

## Authentication

AUTH is optional even under [OAuth enforcement](oauth.md). Send
`AUTH <mechanism> <base64-response>` or omit the response and answer
the single `334 ` challenge. Supported mechanisms get
`235 authentication accepted` by default, even if decoding fails.
A missing mechanism gets `501`, an unsupported one `504`. Replying
`*` to the challenge cancels with `501`.

The account starts at the fixture primary. AUTH selects the account
recorded in `account_id` and used for [Sent filing](#filing-into-sent-opt-in).
Usernames are trimmed and matched against `account.name` ignoring
ASCII case.

| Mechanism | Decoded response |
|---|---|
| PLAIN | `authzid\0user\0pass` with an optional empty authzid. The middle field selects the user. |
| LOGIN | Username alone. There is no second password prompt. |
| XOAUTH2, OAUTHBEARER | An active access token in `auth=Bearer <token>` or `auth=bearer <token>` takes precedence. Otherwise the server looks for `user=...` or `n,a=<user>,` among the `\x01`-separated fields. |

Only XOAUTH2 and OAUTHBEARER use bearer fields to select an account.
An unmatched or undecodable response leaves the current account unchanged,
including on repeated AUTH. Immediately after STARTTLS that account is the primary.
The request log records the mechanism and omits the initial response
and continuation. To simulate denial, override AUTH in Lua.

## Invalid input

A command line containing invalid UTF-8 gets `501 command line is not valid
UTF-8`. The server logs `INVALID_COMMAND` with `detail.reason` set to
`invalid_utf8` and omits the input bytes from the log and reply. It keeps
the session open and leaves the current envelope intact.

An AUTH continuation containing invalid UTF-8 after a `334` challenge gets
`501 AUTH response is not valid UTF-8`. The session stays open. The request
log records the AUTH command with its mechanism and skips the continuation.

## Fault injection (Lua hooks)

Use `on("smtp", command, fn)` with these uppercase command names.
`req.call_index` counts calls to that hook across connections starting
at 1. A fixture can distinguish an initial attempt from a retry.

| Hook | When it runs | `req.payload` |
|---|---|---|
| `AUTH` | After the response, before selecting the account | Uppercase mechanism only |
| `MAIL`, `RCPT` | After sequence and FROM: or TO: checks, before path parsing | Trimmed argument after the colon, including brackets and parameters |
| `DATA` | Before the 354 prompt | Empty string |
| `DATA_END` | After the terminator, before acceptance and the final reply | Message-ID without angle brackets or an empty string |

For example, accept the first message and disconnect before the client
can tell whether it arrived. A retry goes through normally and may
produce a duplicate.

```lua
on("smtp", "DATA_END", function(req)
  if req.call_index == 1 then
    return { action = "drop", record = true }
  end
end)
```

The hook can return three kinds of result.

- `nil` continues normal handling.
- `{ status = "535", message = "denied" }` sends a custom reply.
  A non-numeric status becomes 550. At DATA_END only a 2xx reply
  accepts the submission. Earlier hooks replace the whole command
  even for a success reply. An AUTH override leaves any previous
  binding intact.
- `{ action = "drop", record = true }` closes without replying.
  At DATA_END the default `record = true` accepts the message.
  Set it to false to simulate message loss. Earlier hooks have no
  completed message to record.

A callback execution failure or malformed return (such as an unknown
`action` or a non-boolean `record` on a drop) returns `454` at `AUTH`
or `451` at the other hooks. At `DATA_END` the attempt is refused and
no submission is accepted. See [Lua callback execution failures](../fixture-format.md#lua-callback-execution-failures).

To stall the final reply, call `wait(ms)` inside the DATA_END hook.
A client with a shorter deadline may time out before the reply or
disconnect. Other connections' [Lua hooks](../lua.md) queue behind
the wait.

## Envelope and DATA capture

Use exactly one space after MAIL or RCPT, no space after FROM: or TO:,
and one space before each parameter. Trailing spaces and tabs are
tolerated. A malformed argument gets `501` without changing the envelope.
If path or parameter parsing fails, the reply names the command and
says `path` or `extension parameter` with a reason, without echoing input.

- Enclose paths in angle brackets. The capture preserves case, quoting,
  escapes and UTF-8, stripping brackets and obsolete source routes.
  For example, `<@a,@b:user@x>` becomes `user@x`. `MAIL FROM:<>` gives
  `from: ""`. `RCPT TO:<>` fails, but `RCPT TO:<Postmaster>` works.
- Mailboxes, routes and IPv4 / IPv6 address literals follow the SMTP
  grammar. Non-ASCII characters are accepted in local parts, domain
  labels and parameter values without SMTPUTF8. There is no IDNA check
  or registry check on general address literal tags.
- Parameter names allow ASCII letters, digits and non-leading hyphens.
  A value after `=` must be nonempty and contain no ASCII spaces,
  controls or further `=`. Bare flags have value `""`. Unknown
  parameters work. Keys are uppercased and the last duplicate wins.

A line containing only `.\r\n` or `.\n` ends DATA. Every other line
starting with a dot loses exactly one dot. All remaining bytes,
including original line endings and bare CR, are preserved. Closing
before the terminator produces no attempt, DATA_END row or submission.

## Inspect submissions

`GET /test/smtp/submissions` on the JMAP listener returns a JSON array
in acceptance order across all accounts. It requires no authentication.
Each entry contains the following fields.

| Fields | Meaning |
|---|---|
| `seq`, `received_at`, `raw_size` | Acceptance number, wall-clock time when DATA completed and captured byte count |
| `from`, `from_params` | Reverse path mailbox and MAIL parameter object |
| `recipients`, `rcpt_params` | Parallel arrays in RCPT order, one parameter object per recipient |
| `account_id`, `auth_mechanism` | Connection account and mechanism (null without AUTH) |
| `sent_email_id` | Id of the filed copy or null |
| `parsed` | MIME summary or null if parsing failed |

`parsed` contains `subject`, `text_body_count`, `html_body_count`,
top-level `headers` as ordered `{name, value}` objects and `attachments`.
Each attachment includes `filename`, `content_type`, `size`, `sha256`
and `content_id` (without angle brackets). Size and lowercase hex SHA-256
cover transfer-decoded bytes, including best-effort decoding of malformed
encodings. Use the spool for the actual message bytes.

`DELETE /test/smtp/submissions` returns 204 and clears the array,
leaving Sent copies alone. `POST /test/fixture/reset` clears the array
and restores the original mailboxes. Neither resets the sequence
number nor removes spool files.

## Submission spool

By default, look in `smtp/` beside the readiness file. Use
`--smtp-spool-dir <PATH>` to move it or `--no-smtp-spool` to disable
it. There is no spool if SMTP is omitted from `--listeners`.

**Use a dedicated directory.** Before readiness the server creates
the directory if needed and removes all files matching `<digits>.eml`,
`<digits>.json`, `.<digits>.eml.tmp` or `.<digits>.json.tmp` with
at least four digits. Other names are untouched. Startup refuses
a readiness file, TLS certificate or request log on a spool filename,
including via symlinks. If cleanup fails partway the spool is off
and old files may remain.

Each accepted submission has two files with the same `seq` padded
to at least four digits, starting at `0001`.

- `0001.json` contains the object returned by the submissions endpoint.
- `0001.eml` contains the [captured DATA bytes](#envelope-and-data-capture).

The server publishes JSON first and EML last, each by renaming a
hidden temporary file before the final SMTP reply or recorded drop.
Wait for the EML to know the pair is complete. Concurrent connections
can publish out of order. Sort filenames numerically and identify
messages by Message-ID or recipients.

### Distinguish rejection from a spool failure

A spool error goes to stderr and the [request log](../request-log.md)
without changing the SMTP outcome. If reading `requests.jsonl`,
check the startup `smtp` command `SPOOL`. Its detail has `dir` on
success, `dir` and `error` on failure or `disabled: true` when disabled.

For every complete payload, match the `DATA_END` row to its
`SUBMISSION` row by `attempt`. The first records `message_id`, `size`
and `subject`. The second gives the outcome.

| `outcome` | Meaning |
|---|---|
| `accepted` | Includes `seq` and either `file` (stem such as `0001`), `spool_error` or `spool: "off"`. Includes recorded drops. |
| `refused` | Includes the reply `code`. |
| `dropped` | Disconnected with `record = false`. |

A missing terminal row leaves the outcome unknown. The server may
still be processing the attempt. An early DATA hook that skips the
prompt never receives a payload, even if it replies with 2xx.

## Filing into Sent (opt-in)

Use `fixtures/smtp-file-sent.toml` or enable `file_sent` as shown below.
After AUTH, each accepted submission also creates one email in the
selected account's `role = "sent"` mailbox. This includes a DATA_END
drop with `record = true`, so a client can check Sent after losing the
final reply. Match `sent_email_id` to the filed email.

The copy has `$seen`, uses the fixture delivery anchor for its received
time and can join a thread through In-Reply-To or References. It triggers
the usual change feeds, push and IDLE. IMAP `BODY[]`, the JMAP message
blob, Graph `$value` and Gmail `raw` serve the captured bytes unchanged.

Without successful AUTH or a Sent mailbox, capture still works and
`sent_email_id` is null. Refusals and unrecorded drops create neither
a submission nor a Sent copy.

## Fixture controls

For example, use this TOML block to test an implicit TLS provider that
files Sent copies. The Lua equivalent is
`smtp({ implicit_tls = true, file_sent = true })`.

```toml
[smtp]
implicit_tls = true
file_sent = true
```

In `[smtp]`, set `implicit_tls = true` to negotiate TLS before the
server greeting. Use `--smtp-port 465` for a fixed port or `--smtp-port 0`
for an ephemeral port. Add `--tls-san` with the hostname the client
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
a complete SMTP status line (three digits, a space and text) without
its line ending. Supply at least one command (ASCII letters only) and
one reply. Greeting, extension and reply lines must be nonempty and
contain no CR, LF or NUL.

Before the sequence, a matching verb uses the optional single `before` reply
or normal command handling when omitted. A matching override bypasses
normal command handling, with RSET still clearing the envelope when
the connection stays open.

`fixtures/altibox.toml` combines implicit TLS, a literal EHLO
advertisement and a rule for NOOP and RSET. Both verbs reply with
`250 2.0.0 Ok` before the sequence. After it, both send that reply
followed by `421 4.7.0 alti-v7-smtp3.altibox.no Error: too many errors`
and disconnect. QUIT and message submission still work.
