# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- HTTP, WebSocket push and TLS now use straumr. In-process callers can
  pass an `http::Request<saehrimnir::web::Body>` to `Router::oneshot`
  and collect the response with `response.into_body().bytes().await`.
  The HTTP Date header is fixed at the Unix epoch.
- A nonempty body on an optional JSON route now requires a JSON content
  type. Omitting the header returns 415 and cannot bypass a step guard.
- Startup rejects conflicting fixture and output paths. Downloads reject
  `truncate_at = 0`. Lua `bulk_threads` limits both generated messages
  and total References entries to 10,000,000 per call.
- Graph webhook and Gmail Pub/Sub delivery now requires an HTTP loopback
  receiver.

### Fixed

- Lua scripted emails resolve files relative to the fixture. The fixture
  identity endpoint reports the absolute path for Lua as well as TOML.
- Invalid latency updates leave all previous settings intact.
- A suffix range on an empty download returns 416.

## [0.1.0] - 2026-12-19

Initial release.

[Unreleased]: https://github.com/folknor/saehrimnir/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/folknor/saehrimnir/releases/tag/v0.1.0
