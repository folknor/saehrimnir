# sæhrimnir

Deterministic mock email-protocol server. The boar that's slaughtered
every evening and resurrected every morning - fitting for a
fixture-driven test peer that comes up identical on every spawn.

Used by ratatoskr's sync tests and orchestrated by brokkr. Each
protocol projects from the same fixture, authored in TOML or Lua.
The same fixture and request sequence produce deterministic protocol
responses. Protocol writes and scripted changes can advance fixture
state during a run.

## Protocols

See the [protocol surface references](reference/) for supported
commands, routes, authentication, and fixture behavior. Run
`saehrimnir --help` for the available listeners and port flags.

## Fixtures

Two equivalent authoring formats, dispatched by file extension:

- **TOML** (`fixtures/<name>.toml`): plain declarative config. Easy
  to read and diff. Static only.
- **Lua** (`fixtures/<name>.lua`): Lua script run through
  [dellingr](https://crates.io/crates/dellingr), a pure-Rust
  deterministic sandboxed Lua VM with cost-bounded execution. The
  script populates the same in-memory `Fixture` shape via four
  builders - `fixture({...})`, `account({...})`, `mailbox({...})`,
  `email({...})` - and runs through the same cross-reference
  validation pass as the TOML loader. Both produce a byte-identical
  `Fixture`; `fixtures/jmap-small.{toml,lua}` are the canonical
  example pair.

Lua scenarios can also register reactive callbacks via
`on(protocol, command, function)`. The protocol layer consults the
script before generating its default response; the callback receives
a `req` table with `call_index` plus protocol-specific fields, and
can return `{ status = "...", message = "..." }` to override the
wire response (or `nil` to pass through). See the
[fixture format](reference/fixture-format.md) for callback details.

Inside callbacks (or at script load), three control helpers are
also available:

- `wait(ms)` - block the current dispatch for `ms` milliseconds.
  Useful for latency injection. Other connections queue briefly on
  the dispatcher mutex but unrelated protocol handling continues.
- `mock_done()` - signal the runtime to shut the listeners down
  cleanly (exit 0). First call wins, so a chatty script doesn't
  override an earlier `mock_fail`.
- `mock_fail("reason")` - signal a fault exit. The reason is
  printed to stderr; the process returns a non-zero exit code.
  Lets brokkr observe scenario success/failure via exit code
  instead of polling.

Note that dellingr deliberately omits Lua's unparenthesized
function-call sugar, so builder calls are written `mailbox({...})`
not `mailbox{...}`.

For scale-testing scenarios (test sync against tens of thousands of
emails), `bulk_emails({ count = N, mailbox = "...", seed = ... })`
generates synthetic emails directly into the fixture without going
through per-email Lua allocation, and `bulk_threads({ count,
messages_per_thread, ... })` builds threaded conversations with
proper `In-Reply-To` / `References` chaining. Templates and pools
are lifted from ratatoskr's `dev-seed` crate; deterministic via a
seeded `SmallRng`. `fixtures/jmap-bulk.lua` shows the shape; loads
10k emails in well under a second on a modern host.

## Where to read

- `AGENTS.md` - project rules, layout, and the `brokkr check` /
  `scripts/smoke.sh` workflow.
- `TODO.md` - pending work.
- `reference/orchestration.md` - how brokkr drives us: lifecycle,
  sentinel, env vars.
- `reference/fixture-format.md` - fixture shape and validation rules
  (shared by the TOML and Lua loaders).
- [Protocol surface references](reference/) - wire contracts for the mock listeners.

## Running

Build and run the `saehrimnir` binary:

```sh
"$(brokkr build saehrimnir)" \
    --readiness-file .smoke/ready \
    --fixture fixtures/jmap-small.toml
```

Each listener takes its own `--<proto>-port` flag. Passing `0`
(the default) picks an ephemeral port. The readiness sentinel
records each chosen port as a listener name and port number.

Brokkr's `wait_for_sentinel` watches the file for presence; the
calling code reads the file to extract the per-protocol port.

`scripts/smoke.sh` builds the binary, boots it, drives protocol requests
against the live process, sends SIGTERM, and verifies a
clean exit within the 1-second graceful-shutdown budget.

## Test / admin control plane

A handful of tests-only routes mounted on the JMAP HTTP listener
let harness scripts inspect and reset the binary's in-memory state
across cohort cycles without restarting it:

- `GET /test/smtp/submissions` / `DELETE /test/smtp/submissions` -
  parsed projection of every captured SMTP submission.
- `GET /test/requests` / `DELETE /test/requests` - cross-protocol
  request log of protocol dispatch events (`(protocol, command, received_at, detail)`).
- `GET /test/fixture/identity` - `{ name, path, sha256 }` for the
  fixture source this process was launched with. The digest covers
  the file's bytes as read, so a consumer holding its own copy can
  `sha256sum` it and assert the mock it is driving is the copy it
  thinks it is driving. Publishing is ours; checking is theirs.
- `POST /test/fixture/reset` - restore the post-load fixture,
  rewind the change script, and clear transient test state.
- `POST /test/fixture/step` - apply the next authored change step
  and return the resulting fixture state.
- `POST /test/oauth/invalidate` - drop a token from the OAuth
  store so subsequent userinfo / bearer-enforced requests reject
  it.

See `reference/orchestration.md` for the full contract.

## License

Licensed under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
