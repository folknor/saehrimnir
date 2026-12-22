# Sæhrimnir

Deterministic mock email-protocol server: a test peer for email
clients' sync code. Ratatoskr was the first consumer (spawned by
brokkr's `[ratatoskr]` sync commands); other projects use it too. One
fixture, authored as TOML or Lua, backs every protocol: JMAP, IMAP,
SMTP, Microsoft Graph, Gmail, Google Calendar, Google People, CalDAV,
CardDAV, EWS, plus a mock OAuth provider and account discovery.

Open work is tracked in `bz` (`bz ls`).

## Where to read

Durable facts live in three places, and this file only points at them:

- **Protocol contracts:** `docs/protocols/<protocol>.md`, one per
  protocol (`jmap`, `imap`, `smtp`, `graph`, `gmail`, `gcal`, `people`,
  `caldav`, `carddav`, `ews`, `oauth`, `discovery`). What the mock
  accepts, answers and guarantees on the wire. JMAP also has
  `docs/protocols/jmap-calendar.md` and `docs/protocols/jmap-contacts.md`.
- **Other contracts:** `docs/fixture-format.md` (fixture shape and
  validation, shared by the TOML and Lua loaders), `docs/lua.md`
  (builders, callbacks and exit helpers),
  `docs/orchestration.md` (lifecycle, readiness sentinel, CLI,
  the `/test/*` control plane), `docs/downloads.md`
  (`[[download]]` files), `docs/request-log.md` (the `/test/requests`
  and `requests.jsonl` contract harness scripts match on).
- **How it is built:** the `//!` module docs. Start at `src/lib.rs`
  (module map) and `src/fixture.rs` (the canonical model, per-account
  change logs, transitions). Each `tests/*.rs` header says what it
  covers; each fixture's header comment says what it stages and which
  tests drive it.

These are binding (see Document folders below). Read them before
reaching for the siblings (`../ratatoskr`, `../brokkr`).

## Project constraints

- Keep fixture projections byte-stable for fixed inputs, runtime settings
  and request order. Avoid clocks, random ids and unsorted iteration.
  JSON uses `serde_json::Map` (BTreeMap-backed). Account for ephemeral
  ports, fresh TLS certificates, time anchors, UIDVALIDITY offsets,
  log and submission timestamps and concurrent request order. See
  `docs/orchestration.md` under Reproducible runs.
- `[oauth] enforce = true` enables bearer checks on protected HTTP routes.
  Credentials can select an account even with enforcement off. Userinfo
  always checks its bearer. Public routes include `/test/*` and `/files/*`.
  See `docs/protocols/oauth.md` for coverage and exceptions. IMAP and
  SMTP have their own authentication and account selection rules.
- Every resource belongs to an account; every read and write is
  scoped to one. State is per account: a mutation advances only the
  logs of the accounts it touched.
- One shared fixture per process behind `shared::FixtureHandle`. Never
  hold its guards across `.await` or a Lua callback. Every mutation
  lands inside a transition (`Fixture::mutate` / `record_transition`);
  a write outside one is invisible to every change feed.
- Each protocol projects its own wire shape from the canonical types
  in `src/fixture.rs`, and a write through any protocol is visible
  through every other.
- By default writes store or refuse. Odd server output, lenient
  parsing and successful writes that lose data are intentional client
  test cases only when explicitly enabled. Preserve these opt-ins and
  test both settings. See "Server quirks" in `docs/fixture-format.md`.
  Add a boolean to the owning protocol's `Quirks` struct and read
  `fixture.quirks.<protocol>.<field>` at the narrowest point. Both
  loaders use the same schema. Keep account scope, transitions and
  harness safety intact in every mode.

## Layout

- `src/run.rs` - process entry (argv, fixture load, listener table,
  sentinel, shutdown); `src/main.rs` only calls it, so a git
  dependency can build the binary from a one-line `main`.
- `src/fixture.rs`, `src/fixture/` - the canonical model, loaders'
  shared normalizer, change logs; `src/lua.rs` the Lua loader and
  callback dispatcher; `src/scenario.rs` dispatch by extension.
- One module or directory per protocol: `src/jmap*.rs`, `src/jmap/`,
  `src/jmap_calendar/`, `src/imap.rs`, `src/imap/`, `src/smtp*.rs`, `src/graph/`,
  `src/gmail/` (with co-mounted Google Drive), `src/gcal/`,
  `src/people/`, `src/caldav/`, `src/carddav/`, `src/ews/`,
  `src/oauth.rs`, `src/discovery.rs`, `src/downloads.rs`.
- Shared plumbing: `src/listener.rs` (HTTP listener layers),
  `src/push.rs` (push hub), `src/request_log.rs`, `src/latency.rs`,
  `src/announce.rs`, `src/test_admin.rs` (`/test/*`), `src/mime.rs`,
  `src/timeutil.rs`, `src/recurrence.rs` and `src/recurrence/`,
  `src/tls.rs`.
- `tests/` integration tests, `fixtures/` scenarios,
  `scripts/smoke.sh` boot / curl / SIGTERM check.

## Rules

### General rules

- Don't use gremlins! Em-dash, en-dash, strange quotes, whatever - they're all verboten.
- Don't remind the user of the rules. They wrote them, so they know them.
- The user can exempt you from any rule at any time.

### Bash rules

- Never read or write from `/tmp`. All data lives in the project.
- Never run raw `cargo`, `curl`, `pkill`. Use `brokkr`.

## Commands

Use `brokkr` (not `cargo`) for check/test. It runs a gremlins scan (banned Unicode), then clippy, then tests - clippy denies warnings project-wide, so a clippy failure short-circuits before tests run. Output is never capped or scoped: every diagnostic prints, every time. Errors in files with unstaged changes are listed first.

- `brokkr check` - gremlins + clippy + all tests
- `brokkr check --fix-gremlins` - rewrite banned Unicode in tracked files (em/en dash -> `-`, smart quotes -> straight, NBSP -> space, zero-width/bidi deleted) before checking
- `brokkr check -p <crate>` - scope to one package
- `brokkr check -- --test <file>` - forward args to `cargo test` (args after the second `--` go to the test binary)
- `brokkr test -p <crate> <NAME>` - release-mode focused single-test runner. Always passes `--release --include-ignored --nocapture --test-threads=1`. `<NAME>` is a case-sensitive substring filter (matches both unit and integration tests). Streams the test's own stdout/stderr live and prints a `[test] PASS/FAIL` footer with wall time. Defaults to `--all-features`; runs a second sweep if `[check].consumer_features` is set in `brokkr.toml`.  - `-p, --package <PKG>` - cargo package. Required in this workspace - no default package, and overrides `[test] default_package` in `brokkr.toml` if set.
  - `-N, --repeat <N>` - run the test N times per sweep (flaky-test hunting).
  - `-j, --jobs <N>` - parallel cargo compile jobs.
  - `--raw` - bypass output filtering, print everything cargo emits.
  - `--debug` - build and run the test in dev profile instead of release. Use this for subprocess-lifecycle / IPC / boot-path tests where release-LTO compile time dominates wall time and the optimization level doesn't change the behavior under test. `BROKKR_TEST_BIN_DIR` points at `<target>/debug` accordingly.
## Document folders

The standing layout, across every project. Three live folders plus one retired,
split by durability first, subject second.

| Folder | Contents | Rule |
|---|---|---|
| `reference/` | Durable in-repo reference for anyone working on or with the code - how the thing is built and why: `architecture.md`, `technical-implementation-spec.md`, `performance.md` (the durable record of measured numbers over time), invariants, protocol contracts | Citable from source as a source of truth. What it says must be true. |
| `docs/` | Durable in-repo documentation of how the thing is used - guides, CLI reference, the consumer-facing API surface. Sometimes exposed as a hand-edited VitePress gh-pages site | Same must-be-true rule. |
| `notes/` | Transient - work items (`todo.md`), future plans, hypotheticals, bug reports, research, analysis. Things that will die | No truth guarantee. Nothing durable cites it. |
| `plans/` | Retired | Plan documents are transient: they go in `notes/`. |

`reference/` and `docs/` are both durable and both binding. The difference is
subject, not audience: `reference/` covers how the thing is built and why - what
you need in order to change it safely - while `docs/` covers how it is used. A
developer or library consumer reads both. Where a project publishes a site,
`docs/` is what gets published; the folder means the same thing either way.
`notes/` is neither durable nor binding, which is the whole point of keeping it
separate: a document that may be wrong must not sit where a document that must
be right is expected.

The dependency direction is therefore one-way. `notes/` may cite `docs/` and
`reference/`; nothing durable may cite `notes/` - not a code comment, not
`docs/`, not `reference/`. A code comment must carry its full context, because
it outlives the note.

**Root-level convention files are exempt.** `AGENTS.md`, `CLAUDE.md`,
`README.md`, `LICENSE`, `CHANGELOG.md` and their kin are found by tooling and by
convention at the repository root, and stay there. These folders govern
documents we chose where to put, not files whose location is dictated.

In `notes/`, `docs/` and `reference/` alike, avoid citing source line numbers -
they drift fast.
