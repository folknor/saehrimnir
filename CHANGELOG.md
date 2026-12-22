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

## [0.1.0] - 2026-12-19

Initial release.

[Unreleased]: https://github.com/folknor/saehrimnir/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/folknor/saehrimnir/releases/tag/v0.1.0
