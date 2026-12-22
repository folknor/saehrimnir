# File downloads (`[[download]]`)

Use a linked file to test downloads from a URL embedded in an email,
including retries after interruptions. For a MIME part use an
[email attachment](fixture-format.md#emails) instead. To check files
uploaded to OneDrive or Google Drive use [`GET /test/cloud/files`](orchestration.md#inspect-state-and-logs).

## Try a resume

Use [downloads.toml](../fixtures/downloads.toml) or add this row to
a [fixture](fixture-format.md#first-fixture).

```toml
[[download]]
id = "cut"
size = 100
truncate_at = 40
```

1. Request `GET /files/cut` on the JMAP port. Save the quoted `ETag`.
   Expect 200 with `Content-Length: 100` but only 40 bytes before EOF.
2. Repeat with `Range: bytes=40-` and `If-Range` set to the saved tag.
   Expect 206, `Content-Range: bytes 40-99/100` and 60 bytes.
3. Check both `download` entries in [the request log](request-log.md#file-downloads).
   They have the same staged outcome. The response lines in
   `requests.jsonl` distinguish 200 from 206. Check received lengths
   in the client to confirm the transfer completed.

## Listener and URLs

The JMAP HTTP listener serves two public URLs per file. Both work
without authentication even with `[oauth] enforce = true`.

- `GET /files/{id}/{name}` - Only `{id}` selects the file. You can put
  any display name in `{name}`.
- `GET /files/{id}` - the same file.

`HEAD` answers both with the headers alone. A query string is accepted
and ignored (iCloud file URLs carry ones like `?e=...&k=...`). The path
does not depend on the port, so an email fixture embeds it behind
whatever host the client is configured to use for the link
(`https://cvws.icloud-content.com/files/clip/clip.mov` with that host
mapped onto the mock in development).

### Over TLS

The JMAP listener is plain HTTP. `--files-tls-port <PORT>` binds an
opt-in HTTPS listener serving the same `/files/...` routes (and nothing
else) with the process certificate in `tls-cert.pem` beside the readiness file (or `--tls-cert-out PATH`).
Trust this PEM in the test client. HTTP/1.1 only. `--tls-san <NAME>` (repeatable) adds
subject alt names to that certificate on top of `localhost`,
`saehrimnir.test` and `127.0.0.1`, so a client that pins a real host
(`--tls-san cvws.icloud-content.com`) can be pointed at the mock by a
development resolve override and still verify it. The readiness file omits this listener.
Pass a fixed port or read stderr for the chosen port with `0`.
Map both host and port when the URL uses a different port. Its requests log under
protocol `download` like the plain ones; response statuses are tagged
`files-tls`.

## Fixture

Use one TOML `[[download]]` or Lua `download({...})` per file.
Files load independently of messages. Include the URL in the email
yourself. The server does not rewrite links when it binds a port.

| Key | Meaning |
|---|---|
| `id` | Required. Path segment: ASCII letters, digits, `-` `_` `.` `~`. Must be unique, nonempty and different from `.` and `..`. |
| `name` | File name for `Content-Disposition` (RFC 5987 `filename*`). Defaults to `id`. Nonempty with no `/` or control characters. |
| `data_path` | Bytes from this file, relative to the fixture. |
| `size` | Instead of `data_path`: this many bytes of a fixed repeating pattern (`saehrimnir download stand-in\n`), generated as served, so a multi-gigabyte file needs nothing on disk. Exactly one of the two. |
| `content_type` | Defaults to `application/octet-stream`. No control characters. |
| `latency_ms` | Delay before the response, added to the latency knob's `download` tag. |
| `status` | A 4xx / 5xx answered instead of the file (an expired or missing link). |
| `truncate_at` | Use a positive byte offset below the file size. Zero requires the `truncate_at_zero` quirk. Exclusive with `status`. |

Downloads are static: no protocol mutates them, and
`POST /test/fixture/reset` has nothing to rewind.

## Responses

- 200 with `Content-Type`, `Content-Disposition`, `Content-Length`,
  `Accept-Ranges: bytes` and a strong `ETag`. The quoted tag contains the first 16
  bytes of a SHA-256 digest in lowercase hex. It uses the file bytes
  for `data_path` and a descriptor including size and pattern for
  generated files. The same tag appears across runs and listeners,
  including on 206 and 416.
- `If-Range`: a `Range` is honoured only when `If-Range` is absent or
  equals the `ETag` exactly. Otherwise the whole file is served as 200.
  A weak tag or a date never matches (there is no `Last-Modified`).
- Use lowercase `bytes=` with a single range (first-last, first-, or
  -suffix) for 206 with `Content-Range`. A start past the last byte or
  `bytes=-0` gives 416 with `Content-Range: bytes */<size>`. A malformed
  header or multiple ranges in one header give the whole file.
  For an empty file, a valid single range (including `bytes=-1`) gives
  416 with `Content-Range: bytes */0`. A full GET gives 200 with no bytes.
- An unknown id is 404 with a short text body.
- `truncate_at`: a response whose span crosses the offset announces its
  full `Content-Length`, sends the bytes up to the offset, holds the
  connection briefly, then drops it. A range starting at or past the
  offset does not span it and completes,
  so a client that resumes from where the transfer stopped (with or
  without `If-Range: <etag>`) finishes the file. A client that restarts
  from zero is cut again.

Two [server quirks](fixture-format.md#server-quirks) change these responses.
Set either switch under `[quirks.downloads]`.

- `truncate_at_zero = true` allows `truncate_at = 0` on a nonempty file.
  A full GET or a range starting at zero receives the headers and
  then EOF before any body bytes. Retrying from zero fails again.
  A satisfiable range starting later completes.
- `empty_suffix_206 = true` makes a positive suffix such as `bytes=-1`
  on an empty file return 206 with `Content-Range: bytes 0-0/0` and
  no bytes. `bytes=-0` and `bytes=0-` still return 416 on that file.

Both GET and HEAD record a `download` row using the GET command.
See [file download log entries](request-log.md#file-downloads).
