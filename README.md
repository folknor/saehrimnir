# sæhrimnir

A local mock server for testing mail, calendar and contact sync. Start it
with a TOML or Lua fixture, point your client at the loopback ports and
inspect what it sent. The listeners share one dataset, so you can deliver
a message, mark it read over IMAP and check the result over JMAP. Restart
to replay the fixture from scratch.

## Try an incremental sync

From a checkout with Brokkr and the Rust toolchain installed, run

```sh
bin=$(brokkr build saehrimnir --debug) &&
mkdir -p .smoke &&
run_dir=$(mktemp -d .smoke/run.XXXXXXXX) &&
echo "Readiness file: $run_dir/ready" &&
"$bin" --fixture fixtures/jmap-incremental.toml --readiness-file "$run_dir/ready"
```

Leave the server running. Each line of the readiness file gives a listener
name and a port. Use `127.0.0.1` and the `IMAP` port with STARTTLS, or
open `http://127.0.0.1:<JMAP-port>/jmap/session`. For this fixture the
login is `test@example.com` with any test password. Trust the run's
`tls-cert.pem` for TLS. Use synthetic data and credentials. The test
endpoints require no authentication.

1. Sync the Inbox. It starts with "Welcome" and "Status update".
2. On the JMAP port, send `POST /test/fixture/step` with
   `Content-Type: application/json` and body `{"expect":"new"}`.
3. Sync again. Look for "Lunch?" and inspect `GET /test/requests?stable=true`
   to check which calls the client made. The next steps are `change`,
   `delete` and `move`.
4. Stop the server with Ctrl-C. The run directory retains the request
   log, certificate and any spooled SMTP submissions.

The [harness example](docs/orchestration.md#run-a-sync-check) automates
startup, port discovery, the first step and shutdown with Python.

## User guides

- [Run the server](docs/orchestration.md) covers listener selection,
  ports, TLS, outputs, reproducible runs and shutdown.
- [Control a running test](docs/orchestration.md#test-endpoints)
  covers state snapshots, message injection, steps, push, delays, failures
  and reset.
- [Write a fixture](docs/fixture-format.md) covers the shared data model,
  scripted changes and request triggers in both formats.
- [Write a Lua scenario](docs/lua.md) covers bulk data, callbacks and
  scripted exits.
- [Serve linked files](docs/downloads.md) covers ranges and interrupted
  downloads.
- [Read the request log](docs/request-log.md) covers assertions and
  `requests.jsonl`.

The [example fixtures](fixtures/) live in the repository. If you have
only the packaged crate, start with the [minimal fixture](docs/fixture-format.md#first-fixture).

## Protocols

| Client | Wire contracts |
|---|---|
| Mail | [JMAP](docs/protocols/jmap.md), [IMAP](docs/protocols/imap.md), [SMTP](docs/protocols/smtp.md) |
| JMAP extensions | [Calendars](docs/protocols/jmap-calendar.md), [Contacts](docs/protocols/jmap-contacts.md) |
| Microsoft | [Graph](docs/protocols/graph.md), [EWS](docs/protocols/ews.md) |
| Google | [Gmail](docs/protocols/gmail.md), [Calendar](docs/protocols/gcal.md), [People](docs/protocols/people.md) |
| DAV | [CalDAV](docs/protocols/caldav.md), [CardDAV](docs/protocols/carddav.md) |
| Account setup | [Discovery](docs/protocols/discovery.md), [OAuth](docs/protocols/oauth.md) |

## License

Licensed under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
