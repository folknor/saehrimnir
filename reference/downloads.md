# File downloads (`[[download]]`)

A stand-in for link-hosted large files (iCloud Mail Drop and kin): an
incoming message carries a URL, and the client follows it to download
the file over HTTP. The mock serves fixture-declared files under stable
paths so that link-following path can be exercised.

## Where

On the JMAP HTTP listener, unauthenticated even under
`[oauth] enforce` (the hosted files this stands in for are public
links):

- `GET /files/{id}/{name}` - `{name}` is cosmetic, like JMAP's download
  template; resolution is by `{id}` alone.
- `GET /files/{id}` - the same file.

`HEAD` answers both with the headers alone. The path does not depend on
the port, so an email fixture embeds it behind whatever host the client
is configured to use for the link (`https://maildrop.test/files/clip/clip.mov`
with the client's link host mapped onto the mock in development). The
listener is plain HTTP; there is no TLS on any HTTP listener.

## Fixture

TOML `[[download]]`, Lua `download({...})`, validated by one shared
`downloads::normalize`:

| Key | Meaning |
|---|---|
| `id` | Required. Path segment: ASCII letters, digits, `-` `_` `.` `~`; unique. |
| `name` | File name for `Content-Disposition` (RFC 5987 `filename*`). Defaults to `id`. No `/` or control characters. |
| `data_path` | Bytes from this file, relative to the fixture. |
| `size` | Instead of `data_path`: this many bytes of a fixed repeating pattern (`saehrimnir download stand-in\n`), generated as served, so a multi-gigabyte file needs nothing on disk. Exactly one of the two. |
| `content_type` | Defaults to `application/octet-stream`. |
| `latency_ms` | Delay before the response, added to the latency knob's `download` tag. |
| `status` | A 4xx / 5xx answered instead of the file (an expired or missing link). |
| `truncate_at` | A file offset below the size. Exclusive with `status`. |

Downloads are static: no protocol mutates them, and
`POST /test/fixture/reset` has nothing to rewind.

## Responses

- 200 with `Content-Type`, `Content-Disposition`, `Content-Length` and
  `Accept-Ranges: bytes`.
- A single `Range: bytes=` range (first-last, first-, or -suffix) is
  206 with `Content-Range`; one wholly past the end is 416 with
  `Content-Range: bytes */<size>`. A multi-range or malformed header is
  ignored and the whole file served (RFC 9110 permits this).
- An unknown id is 404 with a short text body.
- `truncate_at`: a response whose span crosses the offset announces its
  full `Content-Length`, sends the bytes up to the offset, holds the
  connection briefly (so hyper flushes the prefix), then drops it. A
  range starting at or past the offset does not span it and completes,
  so a client that resumes from where the transfer stopped finishes the
  file; one that restarts from zero is cut again.

Every request is logged under protocol `download`; see
`reference/request-log.md`.
