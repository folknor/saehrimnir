# Sæhrimnir

Deterministic mock email-protocol server. Test peer for ratatoskr's
sync code, spawned by brokkr's `[ratatoskr]` sync commands. Originally
scoped to JMAP only; now growing to cover every protocol ratatoskr's
sync code talks to (JMAP, IMAP, SMTP, Microsoft Graph, Gmail), all
backed by one shared fixture authored as either TOML or Lua.

All five protocols are implemented for v0. Open work is tracked in
`bz` (`bz ls`), and `reference/` holds the per-protocol surface docs.

## Where to read

- `reference/orchestration.md` - how brokkr drives us: lifecycle,
  sentinel, env vars, brokkr.toml fields.
- `reference/fixture-format.md` - fixture shape and validation rules,
  shared by the TOML and Lua loaders.
- `reference/ratatoskr-jmap-surface.md` - what the JMAP client expects
  on the wire.
- `reference/ratatoskr-imap-surface.md` - same shape, for IMAP.
- `reference/ratatoskr-smtp-surface.md` - same shape, for SMTP.
- `reference/ratatoskr-graph-surface.md` - same shape, for Microsoft
  Graph (mail-sync only in v0; the doc also lists the resource
  categories we'll need to scaffold for later).
- `reference/ratatoskr-gmail-surface.md` - same shape, for Gmail's REST
  API.
- `reference/ratatoskr-people-surface.md` - same shape, for Google
  People API contacts (`/v1/people/me/connections` +
  `/v1/otherContacts`). Hosted on a separate listener since real
  People API uses a different host from Gmail.
- `reference/ratatoskr-gcal-surface.md` - same shape, for Google
  Calendar v3 (`/calendar/v3/users/me/calendarList` +
  `/calendar/v3/calendars/{id}/events[/...]`). Sibling listener
  to Gmail.
- `reference/ratatoskr-ews-surface.md` - same shape, for Exchange
  Web Services SOAP + Autodiscover (`/autodiscover/autodiscover.svc`
  GetUserSettings, `/EWS/Exchange.asmx` FindFolder / FindItem /
  GetItem over public folders + Subscribe / GetStreamingEvents /
  Unsubscribe streaming push). Own listener (`--ews-port`).
- `reference/ratatoskr-oauth-surface.md` - mock OAuth 2.0 provider
  mounted on the JMAP listener (`/oauth/token`,
  `/oauth/userinfo`, `/test/oauth/invalidate`) plus the
  fixture-side `[oauth]` block that gates bearer enforcement on
  the mail listeners.
- `reference/ratatoskr-discovery-surface.md` - account-discovery
  routes (WebFinger / OIDC discovery / Mozilla autoconfig XML)
  mounted on the JMAP HTTP listener. Drives ratatoskr's
  multi-stage discovery cascade.
- `reference/ratatoskr-carddav-surface.md` - CardDAV discovery,
  address book listing, vCard reports and writes, and authentication.
- `reference/downloads.md` - fixture-declared file downloads
  (`[[download]]`, `/files/{id}/{name}` on the JMAP listener), a
  stand-in for link-hosted large files such as Mail Drop.
- `reference/request-log.md` - cross-protocol request log
  (`/test/requests`): per-protocol command / detail-key
  contract harness scripts can rely on.

These surface docs are binding protocol contracts (see Document
folders below). Read them before referring to siblings
(`../ratatoskr`, `../brokkr`) - most facts are already captured
there.

## Project constraints

- Determinism: same fixture in, byte-stable bytes out. Responses
  derive entirely from the fixture; no clocks, no random IDs, no
  unsorted iteration. Output uses `serde_json::Map` (BTreeMap-backed)
  for stable key ordering.
- Auth is opt-in: every protocol accepts any credential by default
  (basic, LOGIN, XOAUTH2, OAUTHBEARER all return success without
  validating). Every HTTP listener (JMAP, Graph, Gmail, gcal,
  People, CalDAV, CardDAV, EWS) switches to bearer enforcement when
  the fixture sets `[oauth] enforce = true`, refusing per RFC 6750
  through `oauth::BearerFailure`; tokens come from the mock OAuth
  provider on the JMAP listener (`/oauth/token`). IMAP and SMTP keep their own
  always-accept auth surfaces. See
  `reference/ratatoskr-oauth-surface.md`.
- Multi-account fixtures: every resource type carries an
  `account_id`, derived from its parent and validated against
  the declared `[[account]]` set at load time.
  `Fixture::*_for(account_id)` helpers expose filtered
  iterators. JMAP advertises every declared account in its
  session resource, each with its fixture-declared
  `isPersonal` (`[[account]] is_personal = false` stages a
  foreign / shared mailbox; the loader used to reject it);
  `primaryAccounts.{core,mail,calendars}` and
  `username` resolve through `oauth::account_from_bearer` so a
  bearer minted for the secondary account sees the secondary as
  its default scope (no-bearer / unknown-token requests fall
  back to primary). Method handlers (`Mailbox/get`, `Email/get`,
  `Email/query`, `Calendar/get`, `CalendarEvent/get`) honour the
  request's `accountId` arg, and so does every `/set`-class method:
  update / destroy ids and every referenced container resolve
  through `jmap_scope::SetScope` (see `src/jmap_scope.rs`).
  Every Graph resource family (mail, calendar, contacts,
  categories) exposes parallel `/v1.0/users/{userId}/...`
  routes alongside `/v1.0/me/...` (`me` aliases the primary;
  unknown userIds return 404 `ResourceNotFound`). `/v1.0/me/...`
  filters reads by the primary account so multi-account
  fixtures' secondary resources don't leak. Mail and contact-folder
  aliases (`inbox`, `default`) resolve within the named account.
  Graph calendar ids are literal, and the singular `/calendar` route
  selects the account's marked default or its first calendar.
  OAuth tokens carry an `account_id` (via an
  optional form field on `/oauth/token`); the Google-family
  listeners (Gmail, gcal, People) scope reads to the bearer
  token's account via `oauth::account_from_bearer`, falling
  back to primary for missing / unknown tokens. The
  `refresh_token` grant (which ratatoskr sends with no
  `account_id`) resolves the account by looking the presented
  refresh token up in the store and mints an access token bound
  to that account, so a secondary account's refresh doesn't
  silently mint a primary-bound token; the `account_id` form
  field still wins when present. IMAP `LOGIN`
  and `AUTHENTICATE PLAIN` / `LOGIN` / `XOAUTH2` / `OAUTHBEARER`
  parse the SASL response and rebind the connection's
  `account_id` (case-insensitive match against `account.name`,
  or token lookup via `TokenStore`); LIST / STATUS / SELECT /
  FETCH then scope by that account. SMTP `AUTH` shares the same
  SASL helpers; `Submission` records the resolved account
  (exposed on `GET /test/smtp/submissions`). CalDAV resolves
  the `{user}` segment in `/principals/{user}/` and
  `/calendars/{user}/...` against every declared account id;
  PROPFIND / GET / PUT / DELETE scope listings + lookups
  through `Fixture::calendars_for`, so a cross-principal
  calendar reference 404s. Unknown principals 404 too.
- One shared fixture per process behind `shared::FixtureHandle`.
  Its read and write guards protect the live image with a single
  `RwLock`. A writer also holds the publication mutex through push
  fan-out after releasing that lock. Guards are never held across
  `.await` or Lua dispatcher callbacks.
- Each protocol projects its own wire shape from the same canonical
  types in `src/fixture.rs`.
- State is per-account (RFC 8620 §1.5.2). `Fixture` carries a shared
  `state_seed` plus `account_logs: BTreeMap<accountId, ChangeLog>`;
  each log owns its monotonic counter, current state token
  (`{seed}.{N}`), and its own bounded transition ring (256). A
  mutation advances only the logs of the accounts it touched
  (`record_transition` splits the `MutationDiff` per owning account
  via `split_diff_by_account`), so account B's churn never moves
  account A's token nor evicts A's `sinceState` boundary. Every
  reporting site reads `Fixture::state_for(accountId)`
  (`primary_state()` for the process-wide admin sites
  `/test/snapshot-state` and `/test/fixture/step`). JMAP
  `sessionState` and the session resource's `state` are NOT data
  state: both read `routes::session_state`, a hash of the session
  document that moves only when the session would (RFC 8620 §3.4);
  a token mismatch marks the client's session stale and the
  account lifecycle requests a reopen.
  Every JMAP `/changes` walks the requesting account's log via
  `Fixture::jmap_changes` (`src/fixture/jmap_changes.rs`), which also
  pages by `maxChanges`: the longest prefix ending at a transition
  boundary that fits the cap and reports no id destroyed that a later
  boundary shows present (RFC 8620 §5.2 ordering), else
  `cannotCalculateChanges`; since the log already holds only that account's ids, no post-walk
  live-account retain is needed. Destroyed-id account/parent
  resolution rides parallel vectors captured at retire time
  (`*_destroyed_accounts` for email / mailbox / calendar /
  contact_folder / category, `*_destroyed_parents` for event /
  contact). Some entries are
  derived, never produced: `record_transition` diffs the fixture
  against `Fixture::observed` (each email's account / thread / JMAP
  visibility / Gmail labels, each mailbox's JMAP counts, and every
  record's account / calendar / folder placement, as of the
  previous transition) to fill `email_jmap` (JMAP visibility),
  `email_label_changes` (Gmail history labels),
  `mailbox_counts_moved` (count-only `Mailbox/changes` updates) and
  `presence` (each touched record's placement before and after), then
  moves the ledger forward. Every mutation must therefore land inside
  a transition: a write after `record_transition` is invisible to the
  next diff. Every record-lifecycle walk (the `*_delta_since*` family
  behind Graph / gcal / People, the JMAP `Calendar/changes`, contact
  and mailbox `/changes` walks, the per-calendar / per-folder
  `ChangeLog::container_delta_since`, and the CalDAV / CardDAV CTags)
  reads `presence`, never the producer id lists; JMAP `Email/changes`
  and `Thread/changes` apply the same end-to-end rule to `email_jmap`
  visibility. A reissued email that changes account or thread is
  recorded there as the old message leaving and a new one arriving.
  JMAP `CalendarEvent/changes` and Graph event notifications read
  `listed_events`, a projection of event and calendar presence at
  both ends of the transition. An event is visible while its parent
  calendar is listed in its account. CalDAV unlisting and restoration
  respectively remove and restore the retained events on these feeds.
  Per-calendar sync and event versions continue to follow stored
  presence through both operations. An id is classified
  by its placement at the window's two ends (both = updated, end only
  = created, start only = destroyed, neither = omitted - the RFC 8620
  §5.2 net result), with "present" meaning "in this container" for a
  per-container walk. That is what makes a reissued id correct: a
  change script may destroy `ev-1` and create a new `ev-1`, in
  separate steps or in one (a CalDAV / CardDAV client does it by
  DELETE then PUT; a PUT of an id still live elsewhere is refused),
  and the id lists
  carry no cross-list order to tell that from create-then-destroy. A
  cross-container move is an update account-wide, a tombstone in the
  container it left and a create in the one it joined.
  Unknown / evicted `sinceState` returns `cannotCalculateChanges`;
  the seed counts as evicted once the ring has dropped anything.
  Out-of-scope JMAP methods (`Email/copy`, etc.) still return
  `unknownMethod`. The send surface is implemented: the
  `Blob/upload` HTTP route (`POST /jmap/upload/{accountId}`,
  stashing bytes in `Fixture::uploaded_blobs`), `Email/import`
  (projecting an uploaded RFC 822 message into a fixture `Email`),
  and `EmailSubmission/set` (delivering a referenced email - moving
  it to Sent via `onSuccessUpdateEmail` or discarding it via
  `onSuccessDestroyEmail`, with `#emailId` back-reference resolution
  against an earlier `Email/set` / `Email/import` response and
  acceptance of a `holduntil` FUTURERELEASE envelope parameter for
  scheduled send). The session advertises
  `urn:ietf:params:jmap:submission` (with a non-zero
  `maxDelayedSend`) at top level and in `primaryAccounts` /
  `accountCapabilities`. Out-of-scope IMAP commands (NOTIFY,
  COMPRESS, etc.) return `BAD`. (`IDLE` is implemented - see the
  IMAP status section.)
- The session advertises `urn:ietf:params:jmap:principals` (RFC 9670)
  unconditionally, and every account advertises
  `urn:ietf:params:jmap:principals:owner` with a `principalId`. That
  pair supports shared owner-email resolution. The session capability
  enables Bifrost's owner-email planning and the account capability's
  id selects the `Principal/get` path. See
  `reference/ratatoskr-jmap-surface.md` for account routing and fallback.
- A fixture can set `[jmap] stalwart_jmap = true` to advertise
  `urn:stalwart:jmap`. `Email/query` accepts `sentAfter` and `sentBefore`
  when the request names that capability in `using`.
- The session advertises `urn:ietf:params:jmap:calendars` iff the
  fixture carries any `[[calendar]]` entries; this gates the JMAP
  `Calendar/*` and `CalendarEvent/*` surface.
- The session advertises `urn:ietf:params:jmap:contacts` iff the
  fixture carries any `[[contact_folder]]` entries; this gates the
  JMAP `AddressBook/*` and `ContactCard/*` surface.

## Layout

- `src/run.rs` - process entry, `run::run(args) -> ExitCode`. Parses
  argv, loads fixture, binds listeners, writes sentinel, serves until
  SIGTERM with a 1-second graceful budget, on its own runtime. In the
  library so a consumer depending on the crate by git (Cargo builds
  only a dependency's library) can build the binary from a one-line
  `main`.
- `src/main.rs` - calls `run::run(std::env::args_os())`, nothing else.
- `src/cli.rs` - clap CLI flags.
- `src/fixture.rs` - canonical types (`Fixture`, `Account`, `Mailbox`,
  `Email`, ...), shared `RawFixture`-shaped intermediate, the
  `normalize` cross-reference validator, and the TOML loader. The
  public `load(path)` dispatches to `lua::load` for `.lua` files,
  TOML otherwise.
- `src/lua.rs` - dellingr-backed Lua scenario loader and reactive-
  callback dispatcher. Exposes the `fixture` / `account` / `mailbox`
  / `email` / `calendar` / `event` builder `RustFunc`s plus `bulk_emails`, `bulk_threads`,
  and `bulk_mailboxes` for synthetic-data scale testing, and the
  control helpers `wait`,
  `mock_done`, `mock_fail`. `on(protocol, command, fn)` is also a
  RustFunc that anchors the callback (via dellingr's `Anchor`, the
  `luaL_ref`-style registry) into a Rust-side `HandlerMap`; the
  script's globals stay clean. `Dispatcher` retains the dellingr
  `State` behind a `Mutex` so protocol handlers can fire callbacks
  via `call_anchor`. Accumulates into a `Builder` (wrapped in
  `LuaExtras` alongside the `MockExit` signal slot) in user_data;
  the LuaExtras stays installed past load so dispatch-time
  `mock_done()` / `mock_fail()` can record their signal. Hands the
  `RawFixture` to `fixture::normalize` so validation is shared with
  the TOML path.
- `src/scenario.rs` - main loader entry point. `Scenario { fixture,
  dispatcher }` bundles the validated fixture with the optional
  callback dispatcher. `scenario::load(path)` dispatches by
  extension.
- `src/templates.rs` - synthetic data pools (names, domains,
  projects, teams, topics) and a `fill_template` primitive used by
  `bulk_emails`. Lifted from `<ratatoskr>/crates/dev-seed/src/
  templates.rs` and pruned.
- `src/sentinel.rs` - atomic readiness-file write (temp + rename).
- `src/mime.rs` - the one MIME tree of a structured email (plain /
  HTML leaf, `multipart/alternative`, `multipart/mixed` with
  attachments), with content-derived boundaries. IMAP `BODY[]` /
  `BODY[section]` / `BODYSTRUCTURE` and the Gmail payload walk it;
  Graph `$value` and the JMAP whole-message blob reach it through
  IMAP's `assembled_rfc822`. See `reference/ratatoskr-imap-surface.md`
  § "Message bodies".
- `src/timeutil.rs` - UTC helpers over `jiff`, and the one timestamp
  syntax check. Timestamps are `jiff::Timestamp` everywhere (fixture,
  wire, request log); the UTC civil <-> instant conversions go
  through `tz::Offset::UTC`. `parse_parts` is the single strict
  `YYYY-MM-DDTHH:MM:SS[.f][Z|+HH:MM]` lexer (jiff alone accepts a
  superset) that every timestamp the mock reads goes through; what
  the pieces mean is each caller's protocol rule, layered on top:
  `parse_authored` (fixtures, change scripts, Lua `start_at`: offset
  required, fraction dropped; or the relative `start-2d3h` form,
  resolved against the process time anchor - `--time-anchor`, else
  process start - so only fixtures using it depend on the clock), and for client wire input
  `parse_wire_instant` (offset required, fraction kept, at most nine
  digits), `parse_utc_date` (RFC 8620 `UTCDate`, `Z` only) and
  `parse_local_date_time` (RFC 8984 `LocalDateTime`, no suffix).
  `resolve_zone` names a client zone (IANA, plus Windows ids for
  Graph via the CLDR table in `src/windows_zones.rs`, generated by
  `scripts/gen_windows_zones.py`) against the tzdb compiled into the
  binary (jiff `tzdb-bundle-always`, system zoneinfo off), so no
  conversion depends on the host; `local_to_instant` places a
  wall-clock reading in it. `wall_clock` renders the request / submission log `received_at`
  with a fixed nine-digit fraction. `rfc2822` spells the mail `Date:` header out
  via `strftime` because jiff's own RFC 2822 printer emits an
  unpadded day and `-0000`, both of which would move the
  byte-stable IMAP / Gmail transcripts.
- `src/tls.rs` - the one per-process self-signed cert +
  `tokio_rustls::TlsAcceptor` every TLS listener shares (SMTP and
  IMAP STARTTLS, the opt-in `--imaps-port` implicit-TLS IMAP
  listener), the shared `Stream` bound that lets a connection swap to
  TLS mid-session, and the bounded handshake. `run.rs` writes the
  cert PEM beside the readiness file before the sentinel so a client
  can trust it as a root (`reference/orchestration.md`).
- `src/b64.rs` - padded standard and unpadded URL-safe base64 over
  the `base64` crate. The shared decoder accepts optional padding,
  with protocol-specific rules for whitespace and alphabets. Gmail
  and Graph raw mail accept both alphabets. SASL uses the standard
  alphabet. The MIME tree wraps the padded output at 76 columns.
- `src/shutdown.rs` - SIGTERM/SIGINT handler.
- `src/listener.rs` - what every HTTP listener shares: `serve_http`,
  the bearer layer (`with_bearer`, taking the protocol's deny body;
  status and challenge come from `oauth::BearerFailure`), the request
  tap the REST listeners run (`with_request_tap`: announce trigger,
  request-log row, latency), and the Google-family error envelope.
  Bearer wraps the tap, so a denied request is never logged to the
  ring nor fires an announce. `run.rs` binds every listener from one
  table in readiness-sentinel order and drains one task list;
  `--listeners` drops entries from that table (JMAP always stays).
- `src/lib.rs` - library surface, the process entry included.
- `src/request_log.rs` - cross-protocol request log. `RequestLog`
  is a cheap-to-clone `Arc<Mutex<Vec<RequestEntry>>>` threaded into
  every protocol layer; each command/dispatch event appends one
  entry. Each entry carries an optional `connection_id: u64`
  (allocated by `src/connection_id.rs::next()` once per accepted
  TCP socket) so harness scripts can group entries by session
  without sæhrimnir locking in an aggregation schema - the
  Phase 7 "one LOGIN + one SELECT per (account, folder) batch"
  assertion is a `GROUP BY connection_id`. `?stable=true` rewrites
  raw ids to dense first-seen indices for byte-deterministic
  snapshots. Read out via `GET /test/requests`, cleared via
  `DELETE /test/requests` or `POST /test/fixture/reset`. See
  `reference/orchestration.md` "Test / admin control plane".
- `src/connection_id.rs` - process-wide monotonic `u64` generator
  plus the `ConnInfo` carrier and `OptConnId` extractor. IMAP /
  SMTP `serve_connection` call `next()` once per accepted
  socket; HTTP listeners go through axum's
  `into_make_service_with_connect_info::<ConnInfo>`. Handlers
  pull the id with the infallible `OptConnId` extractor
  (`Option<u64>` newtype) so test paths that bypass
  connect-info plumbing (`tower::ServiceExt::oneshot`)
  serialize as `connection_id: null` rather than 500-ing.
- `src/discovery.rs` - account-discovery routes (WebFinger /
  OIDC discovery / Mozilla autoconfig XML). Single
  `/{*discovery_path}` catch-all on the JMAP listener, suffix-
  matches in `dispatch` to fan out to the three response shapes.
  Path-relative URLs in fixture docs get prefixed with the live
  listener base URL at emit time; absolute URLs pass through
  verbatim so negative tests can stage non-HTTPS hrefs.
- `src/downloads.rs` - fixture `[[download]]` files served
  unauthenticated at `GET /files/{id}[/{name}]` on the JMAP listener:
  bytes from a file or synthesized from a fixed pattern (`size`),
  single-range 206 / 416, and staged failures (`latency_ms` plus the
  latency knob's `download` tag, a 4xx / 5xx `status`, a `truncate_at`
  offset that drops the connection short of the announced length), a
  strong content-derived `ETag` gating ranges through `If-Range`, and
  the same routes over TLS on the opt-in, unannounced
  `--files-tls-port` (`listener::serve_https`; `--tls-san` adds
  certificate names). Static: nothing mutates them. See
  `reference/downloads.md`.
- `src/oauth.rs` - mock OAuth 2.0 / OIDC provider. `TokenStore` is
  the analogous `Arc<Mutex<...>>` handle for active tokens, also
  cleared by `POST /test/fixture/reset`. Endpoints
  (`/oauth/token`, `/oauth/userinfo`, `/test/oauth/invalidate`)
  mount on the JMAP HTTP listener; bearer enforcement on the
  mail listeners is gated by `fixture.oauth.enforce`.
- `src/routes.rs` - axum router, `AppState`, JMAP HTTP route handlers.
  Also serves the test/admin control plane: `/test/smtp/submissions`,
  `/test/requests` (with `?stable=true` to strip wall-clock
  timestamps for byte-deterministic snapshots),
  `/test/fixture/identity` (`{ name, path, sha256 }` over the fixture
  SOURCE BYTES, so a consumer holding its own copy of a fixture file
  can detect drift between the two copies; publish-only, the consumer
  decides whether to check - see `reference/orchestration.md`),
  `/test/fixture/reset` (rewinds the fixture image to the post-load
  baseline + clears volatile state + clears latency knob; the
  identity survives it),
  `/test/fixture/step` (cursor-driven application of the Lua-authored
  `change(...)` script; one Transition per step, atomic apply),
  `/test/email` (on-demand raw RFC 822 delivery, committed as a
  one-op `email_create` step through the same transaction; cursor
  untouched),
  `/test/snapshot-state` (thin JSON projection of fixture state),
  `/test/latency` (GET / POST per-protocol latency knob).
- `src/latency.rs` - `LatencyKnob: Arc<Mutex<HashMap<String, u64>>>`.
  Each protocol's dispatch entry calls `latency.sleep_for("<tag>")`
  before doing real work; the sum of `"global"` plus the per-tag
  value is the effective delay. Cleared by
  `POST /test/fixture/reset`. The `"attachment"` tag is special:
  it fires once before serving attachment bytes on JMAP
  `/jmap/download/...`, Gmail `/messages/{id}/attachments/{aid}`,
  Graph `/messages/{id}/attachments/{aid}` (JSON + `/$value`), and
  IMAP `FETCH BODY[section]` resolving to an attachment part - the per-protocol fetch path
  ratatoskr's prefetch hits across all four backends. Per-attachment
  overrides keyed by blob_id stack on top: `attachment:<blob_id>`
  adds to the base `attachment` value when that specific blob is
  served, so a script can stage one slow attachment among several
  fast ones (leave `attachment` at 0 to keep the others instant).
- `src/jmap.rs` - JMAP request envelope, dispatcher, per-method
  handlers.
- `src/jmap_scope.rs` - what every JMAP `/set`-class method resolves
  ids through. `CreatedIds` is the RFC 8620 §3.3 request-wide
  creation-id map (`jmap::handle` seeds it from the request's
  `createdIds`, every successful create grows it, the response echoes
  it iff the request sent one). `SetScope` pairs it with the request's
  `accountId` and holds the one rule per container kind (mailbox,
  calendar, address book): resolve a `#creationId`, then require the
  record to exist in that account. `mailbox_parent_cycles` judges a
  `parentId` forest. See `reference/ratatoskr-jmap-surface.md`
  § "Account scoping" / "Creation references".
- `src/jmap_calendar/` - JMAP calendar surface. `mod.rs` holds the
  method handlers (`Calendar/get`, `CalendarEvent/get` / `query` /
  `set`) with account scoping, state guards and the create / patch
  rules that depend on the event being written; `jscalendar.rs` is
  the RFC 8984 wire codec both ways (start / duration / timeZone,
  recurrence rules, alerts, the address-derived participant ids).
  Mutations land via `Fixture::mutate` and append the same
  `event_*` transitions Graph and CalDAV write. `Calendar/changes`
  and `CalendarEvent/changes` are the shared `/changes` handler.
- Calendar status and participants: a cancelled event is still live
  and an occurrence's cancellation is separate from its exclusion.
  The shared roster holds decoded mailboxes and other absolute URIs,
  participant roles and responses. The same calendar address key
  identifies JMAP participant ids and occurrence replies. Matching a
  mailbox to the account keeps the case-insensitive account convention.
  CalDAV and JMAP carry URI-only rows. Graph and Google preserve them
  through mailbox roster writes. JMAP omits VALARMs it cannot express
  and retains CalDAV alarm lines when matching visible alerts are
  echoed.
- Calendar time zones: every stored timed `Event` endpoint is a real
  instant except a FLOATING one (CalDAV writes it: no TZID, no `Z`),
  which is a civil label read in a frame per reader - CalDAV the
  REPORT's `C:timezone` else the collection zone, Graph and Google the
  calendar zone, JMAP the query zone (`Series::in_frame`); a floating
  series keys its slots civilly, so its identity is frame-free.
  `Event::time_zone` is the zone the event was written in, the anchor
  each projection renders it in and a client expands its recurrence
  in. Fixtures author a zoned time as the zone's wall clock, converted
  once at load. Graph, Google and JMAP writes store the zone they name.
  An end written as a DURATION is kept (`Event::duration`: every
  occurrence ends by its nominal days), and a wire start written in a
  DST gap keeps its written clock (`Event::written_start`, the series
  anchor). An all-day event's dates are placed in a frame per
  endpoint: Graph the zone its write named, else
  `Calendar::time_zone`; Google the calendar zone; CalDAV the REPORT's
  `C:timezone`, else the calendar zone (RFC 4791 7.3); JMAP the
  query's zone; UTC otherwise.
- Calendar roles: `Calendar::access_role` (Google's vocabulary) is the
  one rule every calendar listener projects - gcal `accessRole`, Graph
  `canEdit`, the CalDAV privilege set, JMAP `myRights` - and enforces
  on its event writes through `CalendarRole::can_write_events`
  (`Fixture::calendar_writes_events`); deleting the calendar itself is
  the owner's alone. Reads are not gated: the role simulates write
  capability, not free/busy isolation.
- `src/jmap_contacts.rs` - JMAP contacts surface (`AddressBook/get`
  + `ContactCard/get` + `ContactCard/query` + `ContactCard/changes`
  + `ContactCard/set`). Projects fixture `ContactFolder` / `Contact`
  to RFC 9610 AddressBook + RFC 9553 JSContact Card objects;
  mutations land via `Fixture::mutate` and append the same
  `contact_*` transitions Graph `contacts/delta` and the People
  listener observe. `ContactCard/changes` walks the account-wide
  `contact_delta_since_any` since JMAP carries no address-book
  filter on `/changes`.
- `src/jmap_headers.rs` - `Email/get` custom header properties
  (RFC 8621 §4.1.3, `header:{name}[:as{Form}][:all]`): validates the
  ones `properties` names (form permitted per header, §4.1.2) and
  serves them from the assembled message's header block, the bytes
  IMAP `BODY[HEADER]` serves. None is emitted unrequested. Also the
  inverse for `Email/set` create (`encode_create`: a `header:*` value
  encoded back to field text by its form) and the block readers
  `sender` / `field_addresses` behind `Email/get` `sender` and the
  submission From check.
- `src/jmap_limits.rs` - the core limits the session advertises
  (`maxCallsInRequest`, `maxObjectsInGet`, `maxObjectsInSet`) as
  constants `routes.rs` advertises from, and the one place each is
  enforced (request-level `limit` problem, `requestTooLarge`), plus
  `maxChanges` validation. See `reference/ratatoskr-jmap-surface.md`
  § "Advertised limits".
- `src/fixture/jmap_changes.rs` - `Fixture::jmap_changes`, the walk
  behind every JMAP `/changes` and its `maxChanges` paging. See
  `reference/ratatoskr-jmap-surface.md` § "`/changes` paging".
- `src/fixture/blob_ids.rs` - the generated blob ids (`blob-<id>`,
  its `-text` / `-html` / `-raw-body-<n>` / `-raw-attachment-<n>`
  part forms), spelled and parsed in one place, and the rule that
  keeps each naming one email's bytes: no email id extends another's
  by a part suffix, and no authored attachment spells a generated id.
  Checked at load, on change-script `email_create`, and by
  `Fixture::mint_email_id`. See `reference/fixture-format.md`
  § "Generated blob ids".
- `src/jmap_identity.rs` - JMAP Identity surface (RFC 8621 §6):
  `Identity/get` / `Identity/changes` / `Identity/set` (update only)
  over the fixture's `[[send_as]]` sending identities, scoped to the
  request's `accountId`.
- `src/jmap_submission.rs` - JMAP EmailSubmission surface (RFC 8621
  section 7): `EmailSubmission/get` and `/set` (create, cancel through
  `update`, destroy) over per-account submission rows kept in
  `Fixture::account_logs` (reset rewinds them), with their own
  EmailSubmission state token for `ifInState`. FUTURERELEASE holds make
  a row `pending` until canceled (no clock, no delivery); the
  `onSuccess*` implicit `Email/set` runs once after every operation is
  judged. Drives the consumer's scheduled-send reschedule. See
  `reference/ratatoskr-jmap-surface.md` § "Submissions".
- `src/jmap_principals.rs` - JMAP principals surface (RFC 9670),
  `Principal/get` only. Projects each fixture `Account` as its own
  owner principal (`principal-<account_id>`, `email` = the account
  `name`), which is what lets a client resolve a shared / foreign
  mailbox's owner address. The request is issued against the caller's
  account and can ask for a foreign account's principal.
- `src/imap.rs` - IMAP listener, connection state machine, command
  dispatcher, RFC 822 emit.
- `src/smtp.rs` - SMTP submission listener + in-memory submission
  capture log, and `SubmissionJson`, the one projection the
  `/test/smtp/submissions` route and the spool both serve.
- `src/smtp_spool.rs` - on-disk submission spool (`<n>.eml` +
  `<n>.json`, claimed at startup by its name grammar). See
  `reference/ratatoskr-smtp-surface.md` § "Submission spool".
- `src/smtp_path.rs` - the RFC 5321 `MAIL FROM:` / `RCPT TO:`
  argument grammar: the path syntax (brackets, null path, source
  route, `Postmaster`) around the mailbox, giving the bare mailbox
  `Submission::from` / `recipients` hold (`""` for the null reverse
  path), plus the extension parameters. See
  `reference/ratatoskr-smtp-surface.md` § "What the mock must capture".
- `src/addr_spec.rs` - the one mailbox-address grammar (RFC 5321
  `Mailbox`, strict address literals, UTF-8 lenient), parsed component
  by component into the spelling as written plus the unquoted local
  part, and mailbox equality (domain ASCII case-insensitive, local part
  exact). SMTP paths, JMAP identity coverage and the envelope
  angle-bracket check, and fixture account names all parse through it.
- `src/sending_identity.rs` - what a sending identity's address covers
  (`Coverage`: a concrete mailbox, a bare-`*` wildcard domain, or
  nothing). The one rule behind the JMAP submission From / MAIL FROM
  checks and the `[[send_as]]` loader's own-address and account-name
  rules. See `reference/fixture-format.md` § "Sending identities".
- `src/graph/` - Microsoft Graph mock. `mod.rs` (router, AppState,
  catchall 404, bearer middleware), `odata.rs` (query parsing,
  pagination cursors, envelope), `search.rs` (message-list `$filter`
  and KQL `$search` parser + evaluator), `mail.rs` (mail-sync handlers),
  `calendar.rs` (calendar + event handlers, including echo-mode
  POST/PATCH/DELETE that record bodies in the request log),
  `contacts.rs` (contact + contactFolder GETs + contacts/delta
  walker, mutations via change-script), `label_sync.rs` (Outlook
  master category list - GET/POST/PATCH/DELETE on
  `/v1.0/me/outlook/masterCategories`, mutations via
  `Fixture::mutate`), `group_sync.rs` (cross-account groups -
  `/v1.0/groups`, `/v1.0/groups/{id}`,
  `/v1.0/groups/{id}/members` + `/transitiveMembers`
  [+ `/microsoft.graph.user`], `/v1.0/me/memberOf`,
  `/v1.0/users/{id}/memberOf` [both + `/microsoft.graph.group`]),
  `profile.rs` (user profile -
  `/v1.0/me` + `/v1.0/users/{id}`, the first call
  `GraphAccountFactory::open` makes), `directory.rs` (GAL directory
  search on `/v1.0/users` + `/v1.0/me/users`), `settings.rs` (accept-and-ignore
  stubs with no fixture slot: `mailboxSettings` vacation,
  `messageRules` inbox filters, `/subscriptions` webhook push),
  `drive.rs` (OneDrive attachment hosting: `createUploadSession`, the
  anonymous ranged-PUT session routes merged outside the bearer layer,
  `createLink`), `exchange_ids.rs` (`translateExchangeIds` and the
  mock's EWS handle of a mailbox record, `ews.` + hex of the REST id,
  which `src/ews/` resolves in a mixed `MoveItem`),
  `extended_properties.rs` (the modelled `singleValueExtendedProperties`
  - the two reaction properties, reply-threading
  `String 0x1042` / `String 0x1039` and the last-verb marker
  `Integer 0x1081` - with the one id parser, `$filter`
  grammar, projection, write gate and clear every read, write, DELETE
  and the recovery search go through).
- `src/delta_rounds.rs` - server-side sync state for Graph
  `calendarView/delta`: content-addressed snapshots (window plus each
  row's digest) and frozen rounds, in a bounded per-server
  `DeltaStore` handle on `Fixture` whose clones share it (so tokens
  survive reset). Module docs hold the rules.
- `src/cloud.rs` - the resumable-upload byte-state machine OneDrive
  (`src/graph/drive.rs`) and Google Drive (`src/gmail/drive.rs`)
  share, on `SharedHandles::cloud`: pinned total, gaps and differing
  overlaps refused, a replayed window answered with the ack it earned,
  one file per session. Volatile; reset clears entries but never
  rewinds the id counters. `MountBase` is the listener base URL
  `run.rs` layers onto the Graph and Gmail mounts, from which upload
  URLs are built (never the request `Host`). Listed on
  `GET /test/cloud/files`.
- `src/announce.rs` - request-ordered change-script triggers. A
  fixture's `[[announce]]` / `announce({...})` entries name a change
  step plus a request line; `fire_for_request` is called from each
  HTTP listener's logging middleware (graph / gmail / gcal / people)
  and applies the step - through the SAME
  `test_admin::advance_change_cursor` the step endpoint uses - before
  the handler runs. This is the only way to land a change while a
  backfill walk is IN FLIGHT: `POST /test/fixture/step` can only
  interleave between whole request/response pairs. Match counts are
  process-volatile (`SharedHandles::announce_counts`, cleared by
  `POST /test/fixture/reset`) and every fire is logged with
  `announce: true`, because a trigger that silently never fired leaves
  a race gate passing while proving nothing. NOT wired on the JMAP
  listener: its request granularity is per method-call inside one
  POST envelope, so a trigger there would need a different match key
  than `"<METHOD> <path>"`.
- `src/caldav/` - CalDAV mock. `mod.rs` (single-handler dispatch
  on PROPFIND / REPORT / GET / PUT / DELETE / MOVE / MKCALENDAR /
  POST / OPTIONS for the WebDAV verb surface ratatoskr's CalDAV client
  exercises; REPORT dispatch on the strictly parsed root element),
  `query.rs` (calendar-query
  filter grammar: time-range, prop-filter / text-match per VEVENT),
  `sync.rs` (RFC 6578 sync-token + sync-collection over
  `Fixture::event_delta_since`), `xml.rs` (the strict
  namespace-resolved `parse_tree`, DAV property selection and
  `Multistatus` writer shared with CardDAV; MKCALENDAR still uses a
  local-name reader for display name and color),
  `ical.rs` (VCALENDAR/VEVENT round-trip with the subset of RFC 5545
  v0 needs: UID / SUMMARY / DESCRIPTION / LOCATION / DTSTART / DTEND
  / ORGANIZER / ATTENDEE / RRULE / EXDATE / VALARM on read; line
  unfolding, quote-aware content lines, TEXT and RFC 6868 parameter
  escaping). Reuses the existing
  `Calendar` / `Event` fixture types; PUT/DELETE mutate through
  `Fixture::mutate` so Graph `calendarView/delta` observes
  CalDAV writes.
- `src/carddav/` - CardDAV projects personal address books and the
  requesting account's read-only directory gateway. Both REPORTs share
  DAV property selection with CalDAV. The directory gateway reuses the
  People directory's permission and fixture rows and lives outside the
  address book home. See `reference/ratatoskr-carddav-surface.md`.
- `src/gcal/` - Google Calendar v3 mock (sibling listener to
  Gmail). `mod.rs` (router, AppState, bearer middleware,
  `serve` entry, catchall 404), `events.rs`
  (`/calendar/v3/users/me/calendarList`,
  `/calendar/v3/calendars/{id}/events` GET / POST,
  `.../events/{id}` PATCH / DELETE; sync-token + pageToken
  paging; Google-shaped `dateTime`+`timeZone` for timed events
  and `date` for all-day; mutations write through
  `Fixture::mutate` and record `event_*` transitions parallel
  to Graph / CalDAV / JMAP).
- `src/recurrence.rs` - RFC 5545 RRULE parser (the whole DAILY ..
  YEARLY vocabulary; anything else is listed in
  `ParsedRule::unmodelled` and refused by every write), the write
  checks (`check_written_rule`, `check_series`), and in
  `src/recurrence/expand.rs` the one occurrence expander every
  calendar range read uses: Google `singleEvents`, Graph
  `calendarView`, the JMAP `CalendarEvent/query` and CalDAV
  `time-range` matches. Its module docs hold the rules (gap / fold
  resolution, COUNT, EXDATE, instance ids
  `{master}_{YYYYMMDDTHHMMSSZ}` as a reserved namespace, floating
  series keyed and expanded civilly then framed per reader).
  `src/recurrence/floating.rs` holds what the surfaces that cannot
  spell a floating time do with one: Graph and Google read it in the
  calendar zone, and a timing write (any write to a mixed event)
  commits that reading first, refusing rather than losing an edit.
- `src/people/` - Google People API mock (sibling listener to
  Gmail; real People API lives on a separate host). `mod.rs`
  (router, AppState, bearer middleware, `serve` entry,
  catchall 404), `contacts.rs`
  (`/v1/people/me/connections` + `/v1/otherContacts` with
  pageSize / pageToken / syncToken parsing, sync-token
  recovery via 410). Projects fixture `Contact` entries flat
  across all folders (People API has no folder concept).
- `src/gmail/` - Gmail REST mock. `mod.rs` (router, AppState,
  catchall 404), `mail.rs` (profile, labels, threads, history,
  attachments stub, MIME payload builder, base64url),
  `drive.rs` (Google Drive attachment hosting co-mounted on this
  listener: resumable session POST, anonymous session PUT / DELETE
  under `/upload/drive/v3/files/session/`, permissions, `webViewLink`;
  the client reaches it once its Drive base URL points here). People and
  gcal are their own listeners.
- `src/ews/` - Exchange Web Services SOAP + Autodiscover mock
  (own listener, `--ews-port`, AND merged into the Graph
  listener's router by `run.rs` - the harness has no EWS
  endpoint variable, so co-mounting is what makes the surface
  reachable from a harness run). `mod.rs` (router, AppState with
  its own `base_url` for the Autodiscover ExternalEwsUrl, SOAP
  envelope wrap, operation dispatch by first `soap:Body` element,
  and the handlers: Autodiscover GetUserSettings and POX
  Autodiscover; FindFolder / FindItem / GetItem / GetAttachment
  over the `[[public_folder]]` / `[[public_item]]` tree;
  Subscribe / GetStreamingEvents / Unsubscribe streaming push
  wired through `PushHub`), `xml.rs`
  (hand-rolled XML - escape, has_element, element_attr /
  all_element_attr, element_text - caldav-style,
  no XML crate).
- `tests/api.rs` - JMAP integration tests via
  `tower::ServiceExt::oneshot`.
- `tests/imap.rs` - IMAP integration tests over a duplex stream.
- `tests/imap_tls.rs` - IMAP STARTTLS and implicit TLS over real TCP
  through `imap::serve`, with the client trusting only the cert PEM
  `tls::make_identity` returns (the bytes `run.rs` publishes) and
  verifying it against `127.0.0.1` rather than skipping verification.
- `tests/smtp.rs` - SMTP integration tests over a duplex stream.
- `tests/smtp_sent.rs` - `[smtp] file_sent` against
  `fixtures/smtp-file-sent.toml`: an accepted submission filed into
  Sent and served byte for byte over IMAP, a recorded drop filed and an
  unrecorded one not, nothing filed for a refused reply, an
  unauthenticated connection, an account without Sent, or the default.
- `tests/smtp_spool.rs` - the submission spool: octet-exact `.eml`
  (dot-unstuffing, bare LF, non-UTF-8) and the `.json` with attachment
  `sha256`, published before the reply; one terminal `SUBMISSION` row
  per attempt (accepted, refused, dropped); numbering across a clear;
  EOF before the terminator as no submission; a write failure reported
  without changing the reply; the startup claim by name grammar.
- `tests/limits.rs` - the advertised JMAP limits: advertised equals
  enforced, `maxCallsInRequest`, `requestTooLarge` on `/get` (explicit
  and `ids: null`, an over-limit identity listing included) and `/set`,
  `maxChanges` validation and paging through intermediate states.
- `tests/submission.rs` - JMAP submissions and the `Email/set` create
  body: the scheduled-send lifecycle (pending, `EmailSubmission/get`,
  `ifInState`-guarded cancel, `cannotUnsend`, destroy), FUTURERELEASE
  and envelope validation, two-phase `onSuccess*`, uploaded attachments
  and the generated Message-ID on create, `blobNotFound`, and
  `Email/queryChanges`. Against `fixtures/submission-identities.toml`:
  the derived MAIL FROM (Sender, last fields, the identity and wildcard
  fallbacks), recipient dedupe by mailbox, quoted local parts as the
  mailbox they spell, the mail-parser angle-addr limit, and
  `#creationId` identity ids.
- `tests/change_attachments.rs` - a change-script `email_create` with
  an attachment (`fixtures/change-attachment.toml`).
- `tests/identity.rs` - JMAP Identity tests: implicit primary,
  account scoping, update round trip through `Identity/changes` and
  the Gmail `sendAs` projection, and the refusal set.
- `tests/graph.rs` - Graph integration tests via
  `tower::ServiceExt::oneshot`.
- `tests/gmail.rs` - Gmail integration tests via
  `tower::ServiceExt::oneshot`.
- `tests/malformed_mime.rs` - asserts `Email::raw_bytes` flows
  through the JMAP `Email/get` `bodyValues` and Gmail `threads.get`
  `payload.body.data` paths in addition to the IMAP wire. Lets a
  fixture inject anomalous body content for client-tolerance
  testing on every parsed surface.
- `tests/lua_fixture.rs` - asserts the Lua loader produces a
  `Fixture` byte-identical to the equivalent TOML fixture, plus
  error paths.
- `tests/scale.rs` - 10k-email scale-correctness tests against
  `fixtures/jmap-bulk.lua`. Verifies pagination through the four
  protocol layers (JMAP `Email/query`, Graph `messages` and
  `messages/delta`, Gmail `threads`) without drops or dupes.
- `tests/mailbox_delete.rs` - mailbox ids and deletes across
  protocols against `fixtures/mailbox-delete.toml` (a solo, a
  multi-mailbox, a nested, and a label-plus-same-named-keyword message,
  a granted mailbox, Trash and Archive). Pins that a minted mailbox id
  is never reissued (including ids a change script authors), that no
  delete leaves an email naming a gone mailbox, and each protocol's own
  message semantics: IMAP unlinks and destroys orphans, Graph moves to
  Deleted Items before a permanent subtree delete, Gmail strips the
  label and keeps every message.
- `tests/change_routing.rs` - per-lifetime change routing: an id
  reissued across accounts inside one step lands each raw create in
  its own account's Gmail history exactly once, Graph push
  `changeType` follows each account's presence ends (a same-account
  reissue notifies `updated`), and `Email/import` projects Cc, Bcc,
  Reply-To and the Date-derived `sentAt`.
- `tests/graph_draft_identity.rs` - a Graph draft content edit across
  protocols against `fixtures/send-small.toml`: Graph keeps the item id
  and its delta reports one update (and the item's tombstone when the
  replacement is later deleted through JMAP), JMAP and Gmail see the
  old message destroyed and a new one created, the old blob URL stops
  resolving, and a retired id is never issued again.
- `tests/inject.rs` - `POST /test/email` on-demand raw delivery:
  one transition visible through `Email/changes`, raw headers and
  MIME parts reaching `bodyValues`, the script cursor left alone,
  never-reissued ids, reset dropping the message, and refusals
  that mint nothing.
- `tests/backfill_race.rs` - asserts what the MOCK does with a
  mid-walk change: it lands strictly between two pages of one walk, it
  is really published on the change feed (not just applied), and the
  pages either side reflect it as an offset-paged server would. Also
  pins the offset-shift hole a mid-walk delete opens, and that
  `POST /test/fixture/reset` rewinds the trigger counters with the
  fixture. Its module docs state the ceiling explicitly: the mock
  places the change in the request sequence, it does not schedule what
  the consumer's tasks do with it.
- `tests/listeners.rs` - the shared listener plumbing: the three
  RFC 6750 bearer refusal classes on every enforcing listener with
  each protocol's envelope kept, denied requests left untapped, the
  `/test/requests` eviction header, Gmail Pub/Sub only on
  mail-bearing steps, and a Gmail cursor surviving eviction of
  mail-free transitions.
- `tests/lifecycle.rs` - subprocess test that spawns the actual
  binary, polls for the readiness sentinel, hits a real network
  endpoint, sends SIGTERM, asserts a clean exit. Closes the
  coverage gap that `scripts/smoke.sh` covers manually.
- `tests/calendar_roles.rs` - the fixture calendar role on Graph
  (`canEdit`, 403 writes), CalDAV (privilege set, `need-privileges` on
  PUT / DELETE / MOVE, owner-only collection DELETE) and JMAP
  (`myRights`, `forbidden` per item), JMAP `isOrigin`, and the
  MKCALENDAR `calendar-timezone` round trip, against
  `fixtures/gcal-roles.toml`. Also covers mailbox-scoped Graph event
  visibility across CalDAV collection DELETE and MKCALENDAR.
- `tests/calendar_exceptions.rs` - edited single occurrences against
  `fixtures/calendar-occurrences.toml`: Graph time move keeping the
  instance id, the adjacent-day boundary, live inheritance of unset
  fields, per-occurrence RSVP (an answer equal to the inherited one
  kept), delete turning an edit into an exclusion, a reshaped series
  dropping orphaned edits and exclusions, Google instance PATCH, the
  CalDAV detached VEVENT and same-VEVENT query pairing, the JMAP
  `recurrenceOverrides` patch and `text`, and one changed
  `calendarView/delta` row.
- `tests/calendar_occurrences.rs` - occurrence expansion on every
  calendar listener against `fixtures/calendar-occurrences.toml` (an
  Oslo weekly series across DST with an excluded last occurrence, an
  endless all-day daily, a one-off): Google instances and instance-id
  GET / DELETE / PATCH refusal, Graph `calendarView` occurrences and
  calendar-scoped routes, JMAP query by occurrence, CalDAV time-range
  over raw RECURRENCE-ID overrides and in the REPORT's zone, uncapped
  bounded windows, reserved ids and unexpandable rules refused, and
  Graph `calendarView/delta` walking occurrences in frozen rounds. Over
  `fixtures/calendar-frames.toml` (a `P1D` weekly series across the
  Oslo spring-forward, a Tokyo-zoned calendar): a written duration
  ending each occurrence by its day, a gap-written JMAP start recurring
  at the written clock, and all-day dates in their Google / Graph
  frame.
- `tests/calendar_rdates.rs` - RDATE inclusions against
  `fixtures/calendar-rdates.toml` (an Oslo weekly COUNT=2 series with
  an extra, a redundant, a past-COUNT and an excluded inclusion; a UTC
  RDATE-only series; a series whose inclusion is a rule slot): Google
  instances and `RDATE:` lines, Graph occurrences and the omitted
  pattern, the JMAP `{}` round trip (excluded inclusion included),
  CalDAV RDATE store / serve / REPORT and its refusals (PERIOD, before
  DTSTART, a fold's second side), the CalDAV PUT line grammar, and a
  raw body's RDATE driving REPORT.
- `tests/caldav_floating.rs` - floating times: a floating DTSTART
  beside a zoned DTEND stored and framed per REPORT (a point where the
  frame inverts it, same bytes and ETag in every frame), a floating
  UNTIL across a fold, a nominal DURATION across DST, a detached
  occurrence moving between windows, spring-forward slots kept as
  distinct civil keys, a raw floating body timed by itself, MOVE
  reframing in the destination, and Graph / Google reading in the
  calendar zone with civil instance ids, keeping floating through
  metadata writes and committing the zoned reading on timing writes
  (refusing a commit that would lose an edit).
- `tests/gcal.rs` - Google Calendar integration tests via
  `tower::ServiceExt::oneshot`. Covers calendarList, events
  listing with paging + syncToken + 410 recovery, create /
  patch / delete round-trip, and a cross-protocol assertion
  that a Google-Calendar create surfaces in a Graph
  `calendarView/delta`.
- `tests/ews.rs` - EWS SOAP + Autodiscover integration tests via
  `tower::ServiceExt::oneshot`. Covers Autodiscover
  GetUserSettings (ExternalEwsUrl), POX Autodiscover
  (AlternativeMailboxes projection, unknown-mailbox fallback to
  primary, non-Autodiscover body -> POX error doc), the
  dedicated-listener-vs-Graph-mount response identity (plus that
  the merge does not lose a Graph route), FindFolder shallow/deep
  traversal + child/item counts + FolderClass + per-folder
  EffectiveRights, FindItem default + IdOnly shapes
  + unknown-folder error, GetItem body hydration (HTML preferred)
  + attachment metadata + per-item not-found, GetAttachment bytes
  + per-item invalid-id error, and the streaming lifecycle
  (Subscribe -> GetStreamingEvents empty heartbeat -> raw delivery ->
  NewMailEvent drain -> one-shot -> Unsubscribe -> Closed). Batch
  polls exercise request order, duplicate ids and mixed-owner
  rejection without draining. Move events carry both folder handles.
- `tests/ews_mixed.rs` - against `fixtures/ews-mixed-moves.toml`:
  Graph `translateExchangeIds` (per-input verdicts, account scope, a
  mailbox and a message sharing a REST id), the lossless round trip
  of a mailbox message through a public folder and back (Cc,
  Message-ID, HTML body and attachment kept; `$draft` and the owner
  reaction dropped; re-minted attachment ids), an authored public
  item landing in another account, the refusals that change nothing,
  and the staged Autodiscover redirect chain (SOAP address then URL
  redirect then settings at the target, POX, a loop, unserved paths).
- `tests/cloud.rs` - OneDrive (Graph) and Google Drive (Gmail)
  attachment hosting walked as the client walks them: a two-window
  upload past axum's default body limit, replayed windows, rename on
  a name conflict, link / permission and `webViewLink`, cancel, the
  refusals, the session routes answering without a bearer under
  enforcement, and upload URLs never surviving a reset.
- `tests/discovery.rs` - account-discovery integration tests
  via `tower::ServiceExt::oneshot`. Covers WebFinger JRD shape +
  rel filter + emit-time href prefixing, OIDC discovery
  (chained + direct + issuer mismatch passthrough), Mozilla
  autoconfig XML with `${BASE}` substitution, the four
  negative-test escape hatches (404, raw_body, http:// href,
  issuer mismatch), and the catch-all's non-interference with
  the existing JMAP routes.
- `tests/downloads.rs` - `[[download]]` files against
  `fixtures/downloads.toml` (and its `.lua` twin, asserted equal):
  file-backed and synthesized bytes, ranges, a staged status and delay,
  the request log, a truncation over real TCP that announces the
  full length, closes short, and completes on a range resume, ignored
  query strings, the ETag and `If-Range`, and the HTTPS listener
  verified against an extra `--tls-san` name.
- `tests/people.rs` - People API integration tests via
  `tower::ServiceExt::oneshot`. Covers the no-token bootstrap
  + paging via `nextPageToken`, the same-token empty-delta
  contract, the unknown-token 410 recovery, the `/v1/otherContacts`
  list and single read, field-mask enforcement, `searchContacts`,
  `createContact`, the selected-field and etag-guarded
  `updateContact`, the store-or-refuse write rule (labels,
  preferences, addresses, organizations), the photo verbs (against
  `fixtures/people-small.toml`, which adds a contact group and an
  other contact), and directory access permitted-empty vs refused
  (`fixtures/people-directory-empty.toml`).
- `tests/jmap_contacts.rs` - the JSContact projection of every stored
  contact field and the `ContactCard/set` store-or-refuse and carry
  rules, against `fixtures/jmap-contacts-model.toml`.
- `tests/graph_contacts_model.rs` - Graph contact projection of the
  contact model (organizations[0], address slots, phone buckets) and
  the carry rule for what Graph cannot see, the strict contact-list
  `$filter` (across pages, with a doubled quote) and the
  `photo/$value` upload / read with its refusals, against
  `fixtures/graph-contacts-model.toml`.
- `tests/caldav.rs` - CalDAV integration tests via
  `tower::ServiceExt::oneshot`. Covers OPTIONS, the discovery
  walk (root + well-known + principal + home + Depth 0/1),
  PROPFIND on a calendar, GET event ical, REPORT
  calendar-multiget + calendar-query (time-range and text-match /
  prop-filter, with the 403 refusals),
  PUT/DELETE with If-Match, and a cross-protocol assertion that
  a CalDAV PUT surfaces in Graph `calendarView/delta`. Also `MOVE`
  between calendars, its refusals, the PUT 409 for an id live at
  another resource, and 405 for unmodelled verbs. The RFC 6578
  sync-collection lifecycle (initial, no-change, create / update /
  delete / MOVE deltas, token binding to collection and reset epoch,
  request-shape refusals, the delete-and-restore window, the
  tokenless `caldav_empty_report` calendar).
- `tests/carddav.rs` - CardDAV relocation and identity tests via
  `tower::ServiceExt::oneshot`: `MOVE` between address books, its
  refusals, percent-decoded `Destination`, the PUT 409 for an id live
  at another resource, the body-`UID` 400, 405 for unmodelled
  verbs, the vCard projection of labels, PREF, organizations, ADR and
  PHOTO with its refusals and the PUT carry rules, the CardDAV-only
  residue (unmodelled properties kept and served, Apple `X-ABLabel`
  read as a label, the structured N bound to its display name, every
  shape refused that neither can hold), the PUT ETag only for a
  byte-identical card, and that a card's ETag and its book's CTag
  never return to an earlier value across change-log eviction and
  reset.
- `fixtures/jmap-small.toml` and `fixtures/jmap-small.lua` - the
  canonical v0 scenario in both authoring formats. Asserted
  equivalent by `tests/lua_fixture.rs`.
- `fixtures/body-html.toml` and `fixtures/body-html.lua` - one email
  per HTML body shape (plain + HTML, HTML only, plain + HTML with an
  attachment). Drive the body tests in `tests/imap.rs`,
  `tests/gmail.rs` and `tests/graph.rs`; asserted equivalent in
  `tests/lua_fixture.rs`.
- `fixtures/jmap-bulk.lua` - 10k-email scale fixture demonstrating
  `bulk_emails`.
- `fixtures/jmap-medium.lua` - 1,000 generated emails in Inbox.
- `fixtures/jmap-huge-thread.lua` - one Inbox thread with 500 messages
  and chained References headers.
- `fixtures/jmap-many-folders.lua` - 1,000 generated folders in a
  four-way tree, plus Inbox.
- `fixtures/jmap-many-identities.lua` - one send-capable account with
  more sending identities than `maxObjectsInGet` (500 looped aliases
  plus the primary): its `Identity/get` listing is `requestTooLarge`,
  by-id reads and submissions still work.
- `fixtures/submission-identities.toml` - the identity shapes a
  submission is judged against (a concrete alias, a quoted local part
  holding `>`, a `*@domain` wildcard) plus a second account whose
  identity must not be borrowable; the tests import the raw messages
  they submit.
- `fixtures/jmap-oauth.toml` - bearer-enforced
  (`[oauth] enforce = true`) variant of jmap-small. Drives the
  revoked-token-recovery flow asserted in `tests/api.rs`.
- `fixtures/shared-rights.toml` - shared-access rights staged at
  three levels in one fixture: an IMAP read-only (`lr`) and a
  writable (`lrswipkxte`) shared folder, an EWS read-only and
  writable public folder, and a non-personal
  (`is_personal = false`) account for the JMAP session's
  `isPersonal` projection. Drives the rights tests in
  `tests/imap.rs` / `tests/ews.rs` and the non-personal session
  test in `tests/api.rs`.
- `fixtures/imap-shared-copy.toml` - IMAP `UID COPY` / `UID MOVE`
  across the other-users namespace: one owner sharing a read-only
  (`lr`), a writable (`lrswipkxte`) and an insert-only (`lri`)
  mailbox plus an ungranted one, so each source / target rights check
  and the TRYCREATE / NOPERM / CANNOT outcomes can be driven alone.
  Drives the shared COPY / MOVE tests in `tests/imap.rs`.
- `fixtures/imap-rights.toml` - grants that are not all-or-nothing:
  `lte` (listed, never opened - no `r`), `lrs` (READ-WRITE with only
  `\Seen` permanent, so a STORE applies part of itself) and `r`
  (unlisted - no `l` - but selectable by name). Drives the rights
  and EXAMINE tests in `tests/imap.rs`.
- `fixtures/imap-acl-lifecycle.toml` - shared-folder ACL lifecycle:
  two accounts, one grant at load, and a change script that grants a
  second mailbox mid-run (post-attach ACL addition) then revokes the
  first (ACL revocation), plus a third step that revokes a
  now-missing grant to pin the rewind path. Drives
  `tests/acl_lifecycle.rs`, which holds one IMAP connection open
  across both mutations.
- `fixtures/imap-uid-reset.toml` and `fixtures/imap-uid-reset.lua` -
  equivalent IMAP UID-space reset scenario: an expunge that leaves a
  retired slot, then a `mailbox_reset_uids` rebuild that also swaps a
  message for one with the same Message-ID and different bytes, then a
  step that resets the same mailbox twice and must rewind whole.
  Drives `tests/uid_reset.rs` (renumbering, the `* BYE` on a selected
  or idling session, no cross-epoch VANISHED, rollback, fixture reset).
- `fixtures/push-namespaces.toml` - personal + shared + public
  resources in one fixture: a personal mailbox, a shared mailbox
  owned by a second account and granted to the personal one via
  `[[acl]]`, and an org-wide public folder, plus a 2-step change
  script (one arrival per mailbox). Drives the namespace tests in
  `tests/push.rs`: push fires per account, and a public-folder Graph
  subscription is excluded from the fan-out instead of poisoning the
  personal subscription set.
- `fixtures/jmap-incremental.lua` and
  `fixtures/jmap-incremental.toml` - equivalent 2-mailbox /
  2-email baseline plus a 4-step change script (new + change +
  delete + move). Lua form drives the integration tests in
  `tests/step.rs`; TOML form is asserted byte-equivalent in
  `tests/lua_fixture.rs`.
- `fixtures/graph-contacts-small.toml` - 2 contact folders + 4
  contacts exercising the full Graph contact wire shape (bare-
  string sugar, `{name, address}` tables, multi-address contacts,
  empty-emails contact). Drives the read-path tests in
  `tests/graph.rs`.
- `fixtures/graph-contacts-incremental.lua` - 3-step contact
  change script (new + change + delete) driving the
  `contacts/delta` round-trip in `tests/step.rs`.
- `fixtures/graph-reactions.toml` and
  `fixtures/graph-reactions.lua` - equivalent Exchange
  message-reaction fixtures: three baseline messages covering the
  three authorable reaction states (owner type + count, count only,
  neither) plus a 3-step `email_reaction` change script driving one
  message through add -> change -> remove. Drive the
  `singleValueExtendedProperties` tests in `tests/graph.rs` and
  `tests/step.rs`; asserted byte-equivalent in `tests/lua_fixture.rs`.
- `fixtures/graph-reserved-ids.toml` - reserved characters in the two
  identifiers a Graph `$batch` sub-request URL is built from: a
  shared-mailbox account id that is an SMTP address
  (`shared@contoso.com`) and a base64-shaped message id
  (`AAMkAGI2+9/xZ0=`). The client percent-encodes both, so this is the
  fixture that catches a missing (or mis-ordered) decode in the
  hand-rolled `$batch` URL parser; every other fixture uses
  hyphenated ASCII ids that survive no decoding at all. Drives the
  reserved-id batch tests in `tests/graph.rs`.
- `fixtures/gmail-incremental.lua` - baseline (incl. a
  two-message thread) plus a 4-step change script (new + delete
  + label swap + star-one-message-of-a-thread) driving the Gmail
  `history.list` record-type projection in `tests/step.rs`.
- `fixtures/gmail-threads.lua` - Gmail multi-message threads: a
  three-message thread whose messages carry deliberately UNEQUAL
  label sets (so a "the siblings were untouched" assertion cannot
  pass by accident), a single-message control thread, an
  already-trashed two-message thread for the permanent
  `threads.delete` path, and a change step labelling ONE message.
  Stages both drives of the multi-message-thread gate: the consumer's
  own mutation (`messages/{id}/modify` vs `threads/{id}/modify`) and
  a change that arrives from the server. Drives the thread-mutation
  tests in `tests/gmail.rs`.
- `fixtures/gmail-bulk-move.lua` - Gmail bulk mutation: every
  container the bulk paths can name (inbox / junk / trash / archive
  / a roleless `Label_mb-work`) plus messages sitting in SPAM and
  TRASH. Stages the source-carrying bulk move - one `batchModify`
  carrying destination AND source - the exclusive-container
  un-spam / un-trash, and the archive-to-All-Mail path. Drives the
  bulk-mutation tests in `tests/gmail.rs`.
- `fixtures/gcal-roles.toml` - one calendar per Google `accessRole`
  (owner, writer, reader, freeBusyReader), each with an event, so
  every calendar write verb meets a calendar its role allows and one it
  does not, plus an event the account organizes and an invitation from
  someone else. Drives the role, etag / If-Match and recurrence-line
  tests in `tests/gcal.rs`, and `tests/calendar_roles.rs` (the role on
  Graph, CalDAV and JMAP, JMAP `isOrigin`, the MKCALENDAR
  `calendar-timezone` round trip).
- `fixtures/calendar-no-scheduling.toml` - a plain RFC 4791 CalDAV
  store (`[caldav] scheduling = false`): the FALSE branch of a
  client's discovery-derived RSVP capability. Mirrors
  `calendar-rsvp-small.toml` field for field so the advertised
  scheduling is the only difference between the two.
- `fixtures/backfill-race-{created,updated}.lua` and
  `fixtures/backfill-late-tombstone.lua` - cold-start interleavings,
  one scenario per file (a fixture is one mock process, so isolating
  them is what makes each provable). Six bulk messages walked two per
  page while an `announce({...})` trigger lands a change mid-walk.
  CREATED appends an id a later page also serves; UPDATED is the
  negative control (an update must not suppress the backfill's own
  emission, since a cold-start consumer may hold no row for it yet);
  the late tombstone retracts an id an earlier page already delivered.
  The late tombstone is an ORDERING fixture and is deliberately not
  named after the resurrection race - see its header for what it does
  not stage and why. Drive `tests/backfill_race.rs`.
- `scripts/smoke.sh` - boot, curl, SIGTERM verification script.

## Status

JMAP: complete for v0 (session resource, `Mailbox/get`, `Mailbox/query`
(RFC 8621 section 2.3: all five filter conditions plus AND / OR / NOT,
`sortOrder` / `name` / `parentId` comparators with an `id` tiebreak,
`sortAsTree` / `filterAsTree`, position incl. negative, anchor +
anchorOffset with `anchorNotFound`, limit, calculateTotal; the
consumer's mailbox inventory pages through it, and without it every
JMAP sync terminated with `CapabilityChanged`), `Mailbox/queryChanges`
(always `cannotCalculateChanges`), `Email/query` (RFC 8621 §4.4.2
comparators `receivedAt` / `sentAt` / `size` / `from` / `to` /
`subject` / `hasKeyword` / `allInThreadHaveKeyword` /
`someInThreadHaveKeyword` with `isAscending`, advertised
`i;ascii-casemap`, `i;octet` and `i;unicode-casemap` for text keys,
and an `id` tiebreak;
unsupported comparators return `unsupportedSort`;
no `sort` keeps the `receivedAt`-desc default the consumer's walk uses),
`Email/get`, `Thread/get`, `Mailbox/changes` + `Email/changes` walking
the real per-state change log, plus `Email/set` and `Mailbox/set`
mutators honouring the create / update / destroy maps and the patch
shapes ratatoskr drives - `keywords` / `keywords/<flag>`, `mailboxIds`
/ `mailboxIds/<id>`, plus `name` / `parentId` / `sortOrder` / `role` /
`isSubscribed` on mailboxes, with `shareWith` (RFC 9670) accepted but
not stored. Full integration test coverage).
Every `/set` update parses its PatchObject through
`jmap::parse_patch` (RFC 6901 unescaping): a malformed patch (not an
object, bad pointer, one path prefixing another, a pointer whose parent
does not exist) is `invalidPatch`; a well-formed patch naming an
unknown or immutable property, or carrying a wrongly-typed value, is
`invalidProperties` naming the properties (RFC 8620 §5.3). The
consumer classifies both identically (request malformed), keeping the
wire code as evidence.
The methods the consumer can issue that stay `unknownMethod`
(VacationResponse, Quota, SieveScript, ...) and which consumer flow
reaches each are tabled in `reference/ratatoskr-jmap-surface.md`.

JMAP identities: `Identity/get`, `Identity/changes` and `Identity/set`
(update only) in `src/jmap_identity.rs`, projecting the fixture's
sending identities (`[[send_as]]` rows, shared with Gmail `sendAs`).
They ride the `urn:ietf:params:jmap:submission` capability every
account advertises, and the consumer reads them for settings, before every
send (by id, or the full listing it selects an identity from; a send
through a shared / delegate account reads the FOREIGN account's) and
for a scheduled send naming an identity but no From. Every account has
at least its own-address primary row, one concrete identity. Lookups and updates are scoped to the request's
`accountId`. A listing over `maxObjectsInGet` is `requestTooLarge`
(the dispatcher's check, as on every `/get`);
`fixtures/jmap-many-identities.lua` stages one. Create, and destroy of
an existing identity, are per-item `forbidden` (`mayDelete: false`); a
real update advances the account state via `identity_updated`, which
`Identity/changes` walks. `EmailSubmission/set` requires an
`identityId` of the account (RFC 8621 section 7; omitted, unknown or
foreign is `invalidProperties` before any onSuccess action, a
`#creationId` resolving first), and the message From (read from the
assembled header block) must be an address the identity covers
(`forbiddenFrom`), and so must an explicit envelope MAIL FROM
(`forbiddenMailFrom`). Addresses compare as RFC 5321 mailboxes under
the one identity rule (`sending_identity::Coverage`, which the
`[[send_as]]` loader also judges own-address rows by): domain
case-insensitively, local part exactly once unquoted, a bare
`*@domain` identity covering its whole domain. An omitted envelope
derives MAIL FROM from Sender else From, falling back to the identity
(RFC 8621 section 7), and refuses a derived recipient the explicit
envelope rule would (`invalidRecipients`). See
`reference/ratatoskr-jmap-surface.md` § "Identities" and
"Submissions".
Any `Email/set` create or update whose result would be an EMPTY
`mailboxIds` is refused with a per-item `invalidProperties` `SetError`
(RFC 8621 §4.1.1: an Email always belongs to at least one Mailbox, and
JMAP has no All Mail to fall back to). That is deliberately the
opposite of the Gmail listener, where the same shape is a legitimate
archive; see `reference/ratatoskr-jmap-surface.md` § "`mailboxIds` can
never end up empty" before touching either path.
`Thread/get` derives threads from each email's `thread_id`
(`{ id, emailIds }`, emailIds sorted by `receivedAt` ascending,
account-scoped); the consumer's thread hydration and thread-keyed
mutations call it. A server-created message (`Email/set`
create, `Email/import`, Graph JSON and raw-MIME drafts, `POST /test/email`
without `thread_id`) joins the thread its `inReplyTo` / `references`
name when the subjects match (`Fixture::reply_thread`); authored mail
keeps its explicit `thread_id`. `Thread/changes` projects each touched
email's JMAP visibility at both ends of the window onto its thread
(visible membership appeared -> `created`, emptied -> `destroyed`,
changed while it persisted -> `updated`; a member's keyword change
reports nothing, a Thread being only its `emailIds`). The consumer's
mail delta walks `Email/changes` and `Mailbox/changes` and rejects
Thread cursors. It derives thread inventory from Email inventory.
A message carrying IMAP `\Deleted` (fixture keyword `$deleted`) is
invisible to JMAP (RFC 8621 §4.1.1, a MUST): every JMAP read and id
lookup goes through `Fixture::jmap_emails_for`, mailbox counts leave
it out, and `Email/changes` reports it by visibility at both ends of
the window - `record_transition` records each touched email's
before / after visibility (`JmapVisibility`, against the
`Fixture::observed` ledger) - so gaining `\Deleted` is a destroy
and losing it a create. A JMAP write may not set `$deleted`. See
`reference/ratatoskr-jmap-surface.md` § "IMAP `\Deleted` is
invisible to JMAP".
`Email/set` create stores or refuses every property it names (never
drops one): `sentAt`, `inReplyTo`, `references`, `sender` and
`header:*` properties included, the last two kept as ordered extra
header fields (`Email::extra_headers`) rendered after the canonical
block, so every header surface carries them. See
`reference/ratatoskr-jmap-surface.md` § "`Email/set` create".

JMAP principals: `Principal/get` only (RFC 9670), in
`src/jmap_principals.rs`. Serves exactly one consumer flow - the
owner email of a foreign / shared account. The session advertises
`urn:ietf:params:jmap:principals`
(`currentUserPrincipalId` + `accountIdForPrincipal`) and every
account advertises `urn:ietf:params:jmap:principals:owner`
(`accountIdForPrincipal` = the caller's account, `principalId` =
`principal-<that account's id>`). `Principal/get` returns the
standard Get envelope (`accountId` / `state` / `list` / `notFound`)
with each principal as `{ id, type: "individual", name, email }`.
The request account supplies the response state and the ids can
name any fixture account. A completed lookup without an email can
use the account-name fallback. An unavailable lookup leaves the
owner email unset. `Principal/set` / `/changes` / `/query` and
`ShareNotification/*` stay `unknownMethod`.

JMAP contacts: complete for v0 (RFC 9610 over RFC 9553 JSContact),
in `src/jmap_contacts.rs`. Session advertises
`urn:ietf:params:jmap:contacts` whenever the fixture carries any
`[[contact_folder]]` (the JMAP AddressBook). Surface:
`AddressBook/get` (projects each `ContactFolder` - `id` / `name` /
`isDefault` / `myRights` all-true), `ContactCard/get` (no-ids list +
filtered + notFound), `ContactCard/query` (`inAddressBook`, `text` and
date filters, date sorting, position and anchor paging),
`ContactCard/changes` (the account-wide `contact_delta_since_any`
walk; JMAP carries no address-book filter on `/changes`, and a union
of the per-folder walks would report a moved card destroyed), and `ContactCard/set` create /
update / destroy through `Fixture::mutate`. Each `Contact` projects
to a JSContact Card - `@type` / `version` / `uid` / `kind`, `id`,
`addressBookIds` (the contact's folder maps to its AddressBook),
`name.full`, `emails` / `phones` (contexts or label, `pref: 1`),
`addresses`, `organizations` + `titles`, `notes` and a photo
`media` entry; `ContactCard/set` stores or refuses every one
(`invalidProperties`). An update reads the named properties only,
with `organizations` and `titles` interpreted together. Writes to
these lists and `emails` carry a matching stored entry's hidden
department or email display name. See
`reference/ratatoskr-jmap-surface.md` contacts section. Mutations record the same
`contact_*` transitions Graph `contacts/delta` and the People
listener observe, so a JMAP write surfaces cross-protocol.
`ContactCard/set` create mints `mock-contact-<n>` ids. All reads
scope by `accountId`. It drives the consumer's contacts sync flow
(`AddressBook/get` -> `ContactCard/query` -> `ContactCard/get`;
write-back via `ContactCard/set`). `ContactCard/changes` is RFC
surface kept for completeness, like `Thread/changes`.
`AddressBook/set` and `ContactCard/copy` return `unknownMethod`.
`ContactCard/query` sorts by `created` and `updated`, then ascending id.
Both dates are optional, and content edits without a new revision clear
`updated` across providers. CardDAV projects the same revision as `REV`.

JMAP calendars: complete for v0. Session advertises
`urn:ietf:params:jmap:calendars` whenever the fixture has any
`[[calendar]]` entry. Surface: `Calendar/get` (no-ids list +
filtered + notFound; `myRights` from the calendar role, enforced by
`CalendarEvent/set`), `Calendar/changes` (the shared `/changes`
walk), `CalendarEvent/get` projecting fixture `Event` to RFC 8984
JSCalendar (`@type: Event`, `id` / `uid`, `calendarIds`,
`title`, `description`, `start` LocalDateTime in the event's zone,
`duration` ISO 8601, `timeZone` the written zone (UTC for none),
`showWithoutTime` for all-day, `locations` with `loc1` named entry,
`participants` with owner + attendee roles + `sendTo: {imip:
mailto:...}`, attendee ids derived from the address so they survive
a list rewrite),
`CalendarEvent/query` (range reads send the viewer's `timeZone` and
widened `after` / `before` labels with `inCalendar`; search supports
`text`). Each civil time predicate can match a different live occurrence
of the series. The mock sorts by start by default, supports
`start` / `uid` / `recurrenceId` comparators, and applies position
and anchor paging after sorting. The account advertises one calendar
per event, up to 256 participants, inclusive UTC write bounds, and
`mayCreateCalendar: false`. See the JMAP reference for the date
bounds and how updates treat staged records beyond the limits.
The account advertises `maxExpandedQueryDuration: "PT0S"`. An explicit
`expandRecurrences: true` returns `cannotCalculateOccurrences`.
After hydration, the consumer prunes
candidates it can prove are outside the requested window.
`CalendarEvent/changes` (the shared account-wide
`/changes` walk; JMAP carries no per-calendar filter on `/changes`),
and `CalendarEvent/set`
create / update / destroy through `Fixture::mutate`. Mutations
record the same
`event_*` transitions Graph and CalDAV write, so a JMAP
create surfaces in a follow-up Graph `calendarView/delta`.
Integration tests in `tests/jmap_calendar.rs` cover the
read-path projection, the changes envelope, the create /
update / destroy round trip, and the cross-protocol
visibility assertion.

IMAP transport: all three security modes (plain, STARTTLS, implicit TLS). The plain
listener offers `STARTTLS` pre-auth; `--imaps-port` binds an opt-in
implicit-TLS listener announced as a conditional `IMAPS` sentinel
line. Connections run over a type-erased `Box<dyn tls::Stream>` so
STARTTLS swaps the stream in place; `imap::Handles` bundles the
process handles (including the acceptor) a connection is served
with. See `reference/ratatoskr-imap-surface.md` § "Connection
lifecycle".

IMAP: complete for v0's read path (greeting, `CAPABILITY`, `LOGIN`/
`AUTHENTICATE`, `ENABLE QRESYNC`, `NAMESPACE`, `LIST`, `STATUS`,
`MYRIGHTS`, `GETACL`, `SELECT`/`EXAMINE`/
`CLOSE`, `UID SEARCH`, `UID FETCH` with full RFC 822 body emission
including `multipart/mixed` for fixtures with attachments,
`ENVELOPE` (RFC 3501 7.4.2 structured envelope), `BODYSTRUCTURE`,
`BODY[N]` and `BODY[N.MIME]` sub-part fetch, the RFC 7162 CONDSTORE /
QRESYNC delta surface: `SELECT`/`EXAMINE` parse the `(CONDSTORE)` and
`(QRESYNC (<uidvalidity> <modseq> [<known-uids>]))` select-parameters
(`parse_select_args`; an unknown param or trailing junk replies
`BAD`, and so does QRESYNC before `ENABLE QRESYNC`); `HIGHESTMODSEQ` is real (`Fixture::imap_highestmodseq` =
per-account change counter + 1, so `1` on a never-mutated fixture and
advancing on every mutation); per-message `MODSEQ`
(`Fixture::email_modseq`) is the email's own last-change counter + 1;
`UID FETCH ... (CHANGEDSINCE <n>)` filters per-message on that real
modseq (and auto-appends `MODSEQ` to the response per RFC 7162
3.1.4.1) so a mutated message surfaces in the next delta FETCH while
untouched ones are skipped; and a `(QRESYNC ...)` `SELECT` emits
`* VANISHED (EARLIER) <uids>` for expunged UID-history slots, then a
`FETCH (UID FLAGS MODSEQ)` per message changed since the parameter's
modseq, both bounded to the client's known-UID set; a SELECT that
replaces a selection first sends `* OK [CLOSED]`. Client literals
(`{n}`) are framed by octet count in the command reader and read by
every astring and SEARCH string argument. A never-mutated fixture still reports
`HIGHESTMODSEQ 1` / `MODSEQ (1)`, so baseline snapshots stay
byte-stable. See `reference/ratatoskr-imap-surface.md` for the
inventory FETCH projection and SEARCH criteria. Message bytes come
from the shared MIME
tree in `src/mime.rs`: a single text/plain or text/html leaf,
`multipart/alternative` (plain then HTML) when both are stored, inside
`multipart/mixed` when the email has attachments; boundaries are
content-derived, never the id; `BODY[section]` takes dotted paths.
Plus a persistent mutation surface:
`UID STORE`, `UID COPY`, `UID EXPUNGE`, and the mailbox-CRUD commands `CREATE` / `RENAME` / `DELETE` (`RENAME` re-parents to serve the client's container move; `DELETE` removes the mailbox with its messages - each loses the membership and one left in no mailbox is destroyed - refusing only `INBOX` and a mailbox with inferiors; the Graph and Gmail deletes share the same `Fixture::destroy_mailbox_cascade`, so no delete leaves an email naming a gone mailbox, and every protocol's create mints through `Fixture::mint_mailbox_id`, which never reissues a destroyed id). Each takes a brief
write guard, mutates the shared `Fixture`, bumps `state`, and
records a transition so the change surfaces in the next JMAP
`Email/changes`. `UID STORE` translates IMAP wire flags
(`\Seen`, `\Flagged`, `\Draft`, `\Answered`, `\Deleted`) into
fixture keywords (`$seen`, ...) and back, supporting `+FLAGS` /
`-FLAGS` / `FLAGS` plus `.SILENT`. `UID COPY` adds the target
mailbox id to the matched email's `mailbox_ids[]` and allocates
a fresh UID in the target via `Fixture::assign_uid`; unknown
target returns `NO [TRYCREATE]`. `UID EXPUNGE` drops every
matched message that carries `\Deleted` from the current
mailbox, retiring its slot in `mailbox_uid_history` (so the UID
is never reused) and destroying the email entirely when its
last mailbox membership goes away. Integration tests in
`tests/imap.rs` drive both the full initial-sync transcript and
the persistent writeback / copy / expunge round-trips, plus
RFC 3501 §2.3.1.1 UID-stability regressions.

Shared folders (NAMESPACE / ACL, RFC 2342 + 4314) drive
ratatoskr's A5c shared-folder sync. `CAPABILITY` advertises
`NAMESPACE ACL`. A fixture `[[acl]]` grant (`mailbox_id` /
`identifier` / `rights`, decoupled from `Mailbox` as a top-level
table) shares an owned mailbox with another declared account.
`NAMESPACE` returns the personal (`("" "/")`) + other-users
(`("#user/" "/")`) namespaces when the fixture can ever share a
mailbox (`Fixture::imap_advertises_other_namespace`: any static
`[[acl]]`, any scripted `acl_grant`, or a non-personal account) and
`(("" "/")) NIL NIL` otherwise; `LIST "" "#user/*"` enumerates the
grantee's shared mailboxes as `#user/<owner>/<path>` (a bare
`LIST "" "*"` stays personal-only); `MYRIGHTS` / `GETACL` report
rights (owner holds `lrswipkxtea` implicitly, grants default
`lr`; reading the ACL through GETACL needs the administer right `a`,
so a grantee without it is refused). `UID COPY` answers a tagged
`OK [COPYUID ...]` for the UIDs it assigns; `UID MOVE` sends it as an
untagged OK before its expunge report and tags `[HIGHESTMODSEQ n]`;
both withhold it when the target lacks `r`. `SELECT #user/<owner>/<path>` records the owner on the
connection's `Selection` (`owner`), and every selected-mailbox read
(`UID FETCH` / `UID SEARCH` / `IDLE`) scopes through
`effective_account()` so a shared SELECT reads the owner's
messages while the connection stays authenticated as the
borrowing account. A shared folder the account holds no grant on
`NO`s on SELECT/MYRIGHTS/GETACL (`NO [NOPERM]` when the path names a
real mailbox). SELECT / EXAMINE / STATUS need `r` (STATUS resolves
`#user/` names like SELECT and reports the owner's counts) and LIST
needs `l`. The connection's one `Selection` records the mode, and
every selection write (`UID STORE`, `UID EXPUNGE`, the source of
`UID MOVE`) goes through one gate, `selection_write_refusal`, under
the mutation's own write guard: an EXAMINE refuses `NO [READ-ONLY]`,
then the live rights (`Fixture::rights_for`, so a mid-session revoke
moves the gate) must hold `e` for EXPUNGE / `te` for MOVE; STORE is
judged per flag (`s` `\Seen`, `t` `\Deleted`, `w` the rest - the
`flag_right` table PERMANENTFLAGS is also derived from), applying
what the rights cover. A rights change on the open selection is
announced untagged (PERMANENTFLAGS, READ-WRITE / READ-ONLY) before
the next command and on IDLE wakes; read access stays latched.
`UID COPY` / `UID MOVE` resolve personal and
`#user/` targets alike and check both sides under their write guard
(`copy_move_target`): COPY needs `i` on the target, MOVE `t` + `e` on
the source plus `i` on the target; a same-owner shared target is a
plain membership add, a different-owner one is `NO [CANNOT]`
(`fixtures/imap-shared-copy.toml`). A `SELECT` with no write-shaped right
(none of `iwset`) completes `OK [READ-ONLY]` while still naming the
verb the client issued. So `rights = "lr"` is a read-only shared
folder and `rights = "lrswipkxte"` a writable one.
`fixtures/imap-shared.toml` +
`tests/imap.rs` cover the discovery walk, listing scope, rights
reporting, cross-account FETCH isolation, and the write gate;
`fixtures/shared-rights.toml` stages a read-only and a writable
shared folder in one fixture so the two can be told apart.

Grants are mutable mid-run: the change script's `acl_grant` /
`acl_revoke` ops add / withdraw a grant through the same
`POST /test/fixture/step` path as every other op, and each ACL touch
advances *both* the owner's and the grantee's state token (a grant
changes what the grantee's other-users namespace contains). Because
LIST / SELECT / MYRIGHTS / GETACL all re-resolve grants from the live
fixture per command, a grant or revoke is visible on an already-open
connection with no reconnect. `fixtures/imap-acl-lifecycle.toml` +
`tests/acl_lifecycle.rs` cover both directions.

UIDs are assigned by `Fixture::mailbox_uid_history`: an
insertion-ordered list of email ids per mailbox. Each addition
(load-time email declaration, JMAP `Email/set` create / mailboxIds
add, change-script `EmailCreate` / `EmailMove`, IMAP `UID COPY`)
calls `Fixture::assign_uid` to push the next slot; deletes /
moves-out call `retire_uid` to flip the slot to `None`. Slots
are NEVER reclaimed, so existing UIDs stay stable and UIDNEXT
(`uid_history.len() + 1`) only ever grows. Sequence numbers are
the position in the live (non-retired) view, computed by the
FETCH path. UIDVALIDITY is per mailbox incarnation
(`Fixture::imap_uidvalidity`): a mailbox that was never recreated
reports 1, and one created at a path (or under an id) a deleted or
renamed-away mailbox held gets one more than the highest value ever
held there, with a fresh UID space. The opt-in `--uidvalidity-epoch <N|now>`
offsets every reported value by `N`, and `/test/fixture/reset` then
moves it past every value the run reported, so a restart or rewind is an
incarnation change a caching client detects. A rewind that would exceed
the wire limit returns HTTP 409 and preserves the live state.
The change script's `mailbox_reset_uids` op moves it on a mailbox that stays live (an
index rebuild): next UIDVALIDITY, live messages renumbered from 1,
committed inside `record_transition` so a failed step leaves no
trace. A session whose selected mailbox changed incarnation (reset,
delete, any `/test/fixture/reset` rewind - tracked by the fixture's
`reset_epoch`, which the rewind keeps and bumps, and announced to
idlers by a wake of every IDLE waiter) is closed
with `* BYE`, checked before
every command and again under the guard each UID-resolving command
uses (`Conn::selection_is_stale`). See
`reference/ratatoskr-imap-surface.md` § "Mailbox incarnations" and
§ "UID-space reset".

SMTP: complete for v0's submission path (greeting, EHLO,
AUTH PLAIN/LOGIN/XOAUTH2/OAUTHBEARER, MAIL FROM, RCPT TO, DATA with
dot-stuffing reversal, RSET, NOOP, QUIT). MAIL FROM / RCPT TO
paths are parsed per RFC 5321 (`src/smtp_path.rs`) and captured as
bare mailboxes, angle brackets and source route removed, `""` for
`MAIL FROM:<>`; a bracketless or malformed path is `501` and the Lua
`MAIL` / `RCPT` hooks still see the raw argument. Their
extension parameters (SIZE, BODY, ENVID, NOTIFY, ORCPT, ...) are
parsed and surfaced as `Submission::from_params` /
`Submission::rcpt_params` (BTreeMaps keyed upper-case). STARTTLS is
advertised when the listener is constructed with a `TlsAcceptor`
(set up by `src/tls.rs`); on upgrade the per-connection state
machine swaps its boxed stream to a `TlsStream<...>` and discards
prior session knowledge per RFC 3207. `Submission::parse_mime()`
exposes a server-side MIME projection of the captured bytes
(subject, text/html bodies, attachments) so tests can assert on the
sent message without each pulling in `mail-parser`. Submissions
captured in an in-memory `SubmissionLog` that tests read directly.
The same `SubmissionLog` handle is also exposed to harness scripts
over the JMAP HTTP listener: `GET /test/smtp/submissions` returns a
parsed-projection JSON array (connection envelope plus subject /
body counts / attachment metadata with `sha256`; raw bytes not
serialized), and `DELETE /test/smtp/submissions` returns 204 and
clears the log so tests can assert on a clean window without
restarting the binary. For filesystem-only consumers every logged
submission is also spooled to `smtp/` beside the readiness file as
`<n>.eml` (octet-exact capture) + `<n>.json` (the route's object),
published before the reply, with one terminal `SUBMISSION`
request-log row per DATA attempt (`src/smtp_spool.rs`; see
`reference/ratatoskr-smtp-surface.md` § "Submission spool"). Integration tests in `tests/smtp.rs`,
including a TCP-level STARTTLS round-trip; the route shape is
covered in `tests/api.rs`.

Graph: mail-sync, calendar, contacts, master categories, and
groups are complete for v0. Profile: `GET /v1.0/me` +
`GET /v1.0/users/{id}` (`me` aliases the bearer-resolved account,
named ids resolve declared accounts, unknown ids 404
`ResourceNotFound`) project the account as a Graph user
(`id` / `displayName` / `mail` / `userPrincipalName`). This is the
FIRST request `GraphAccountFactory::open` makes (to learn the
account's own address); without it the bare `/v1.0/me` path fell to
the catchall 404 and no Graph account could open. `GET /v1.0/users`
+ `GET /v1.0/me/users` serve GAL directory search over declared
accounts with advanced `$search`, a `startswith` filter for fallback,
and OData paging (see the Graph surface contract). Mail:
`/v1.0/me/mailFolders` (list, by-id, by-well-known-alias,
childFolders; plus CRUD - POST create [top-level + childFolders],
PATCH rename, POST `/move` re-parent [`msgfolderroot` = top], DELETE,
all mutating the shared `Mailbox` set with `mailbox_*` transitions;
DELETE moves a folder under Deleted Items (recoverable; it needs a
`role = "trash"` mailbox and refuses default folders), and only a
delete from inside Deleted Items is permanent, destroying the subtree
and its messages - see `reference/ratatoskr-graph-surface.md`), `/v1.0/me/mailFolders/{id}/messages` (with `$top` /
`$skip` / `$skiptoken` / `$filter`), `/v1.0/me/mailFolders/{id}/
messages/delta` (initial dump; follow-up `$deltatoken` calls walk the
account's change log and compare the folder's committed message memberships
at the two ends of the window. Added and updated items are full bodies.
Moves out and deletes are Graph `@removed` tombstones. Each walk ends on a fresh
deltaLink; `$deltatoken=latest` shortcut; unknown/evicted token falls
back to a full dump), `/v1.0/me/messages/{id}` (single-message GET projecting
the email - the per-id read the client hydrates through `$batch`; 404
`ErrorItemNotFound` on unknown id - plus PATCH writeback mapping
`isRead` <-> `$seen`, `flag.flagStatus` <-> `$flagged`, `categories`
<-> user keywords through `Fixture::mutate` with an `email_updated`
transition (also used for Graph importance and the last-verb marker),
DELETE and POST
`.../permanentDelete` (both retire UID slots and record
`email_destroyed`),
and `POST /v1.0/me/messages/{id}/move` (re-parents to the body's
`destinationId`, syncs UIDs, records `email_updated`)),
`/v1.0/me/messages/{id}/$value`
(assembled RFC 822 bytes - the client's raw body-fetch
path; reuses the IMAP module's `assembled_rfc822` so the two body
surfaces agree byte-for-byte), `POST /v1.0/$batch` (Graph JSON
batching: holds one write guard and routes each sub-request through
the shared message cores. The client batches GET hydration, PATCH,
POST `.../move`, POST `.../permanentDelete`, and extended-property
reads and clears. The mock also accepts message DELETE in a batch.
Each sub-request has its own status. Sub-request URLs are PERCENT-ENCODED by
the client (`@`, `/`, `+`, `=` are escaped), and this
parser is hand-rolled rather than axum-routed, so it splits the path
on its RAW `/` separators and decodes each segment afterwards
(`odata::decode_path_segment`). Both halves of that order matter: no
decoding and `/users/shared%40contoso.com` misses
`Fixture::account`; decoding first and a `%2F` inside a message id
becomes a segment boundary. Only the path is decoded - the query
keeps its own rules, where `+` is a space),
`/v1.0/me/messages` (account-wide collection honouring
`$filter=conversationId eq '...'` for the client's thread fetch, with
`$top` / `$skiptoken` paging; it and the folder list evaluate
the client's message-search `$filter` and KQL `$search` through
`src/graph/search.rs`, answering 400 for anything unmodelled rather
than the full list; plus POST = draft create -
the handler branches on `Content-Type`: `application/json` stores a
`$draft` Email from the structured Message [Drafts-role mailbox, or
the first mailbox; its reply-threading extended properties become the
draft's In-Reply-To / References, see "Reply threading" below], while
`text/plain` is the client's raw-MIME import
(the channel ratatoskr's MDN read-receipt dispatch uses) carrying STANDARD base64 of the RFC822 octets, parsed
into the `$draft` via `create_draft_mime_core` and addressed per the
MIME `To:`; either way GET/PATCH find it),
`POST /v1.0/me/messages/{id}/send` (202; files the draft into the
Sent-role mailbox and drops `$draft`, so a follow-up `messages/delta`
returns the sent copy). Calendar: `/v1.0/me/calendars` (list +
literal by-id + events list with `$top`/`$skiptoken` pagination +
delta view + non-delta `calendarView?startDateTime=&endDateTime=` range
read the client drives, both bounds required,
occurrences expanded), `GET /v1.0/me/calendar` and
`POST /v1.0/me/calendar/events` for default selection,
`/v1.0/me/events/{id}` GET / PATCH / DELETE, plus
`POST /v1.0/me/calendars/{id}/events`, plus RSVP
`POST /v1.0/me/events/{id}/{accept|decline|tentativelyAccept}`
(202, also served under the calendar-scoped event path). RSVP writes
the account's own attendee status, at the occurrence level when
addressed by instance id, and the event projection exposes it as
`responseStatus`. Calendar mutations are
persistent: POST/PATCH/DELETE on `/v1.0/me/events` mutate the
shared fixture, bump `Fixture::state`, and record `event_created`
/ `event_updated` / `event_destroyed` in the change log.
`calendarView/delta` is the client's event inventory and change lane
(a bounded window): it serves the rows `calendarView` serves for its
window (occurrences, never a master) out of frozen, window-scoped
rounds of server-side sync state (`src/delta_rounds.rs`), each
follow-up round the rows new or changed since the client's snapshot
plus Graph tombstones (`{ id, "@removed": { reason: "deleted" } }`)
for every id that left the window; an unknown or evicted token is 410
`syncStateNotFound`. See `reference/ratatoskr-graph-surface.md`.
Contacts: `/v1.0/me/contactFolders` (paged list + by-id + `default`
alias), `/v1.0/me/contactFolders/{id}/contacts` (paged list with
`$top` / `$skiptoken`; `$select` parsed and ignored, so the full
contact projection is emitted),
`/v1.0/me/contactFolders/{id}/contacts/{cid}` (folder-scoped
single), `/v1.0/me/contacts/{cid}` (folder-agnostic single),
`/v1.0/me/contacts` (default folder list with `$top` / `$skiptoken`),
`/v1.0/me/contactFolders/{id}/contacts/delta` and
`/v1.0/me/contacts/delta` (bootstrap pages by contact id and pins
the starting folder and state through the final-page deltaLink;
follow-ups walk the account log, with a `$deltatoken=latest`
shortcut). Unknown or expired continuation links return 410
`syncStateNotFound`. Mutations land via change-script ops
(`contact_create` / `contact_update` / `contact_destroy` plus
folder counterparts) routed through `Fixture::mutate`; tombstones
use the Graph `{ id, "@removed": { reason: "deleted" } }` shape.
Direct wire verbs too: `POST /me/contacts` (default folder) +
`POST /me/contactFolders/{id}/contacts` create, `PATCH
/me/contacts/{id}` sparse update of modelled fields (read-only dates
are accepted as echoes), `DELETE
/me/contacts/{id}`, all through `Fixture::mutate` with `contact_*`
transitions. The contact list `$filter` is exactly
`emailAddresses/any(a:a/address eq '...')` (OData-unescaped); any
other filter is 400. Contact photo: `PUT` / `GET
.../contacts/{id}/photo/$value` (JPEG, at most 4 MB) store and serve
the same photo People, JMAP and CardDAV read.
Master categories: `/v1.0/me/outlook/masterCategories` GET (list +
single) + POST / PATCH / DELETE. Flat per-account (no folder
scope, mirroring real Graph). POST mints `mock-category-N` when
the body omits `id`, or honours a client-supplied id when present
(409 on collision). Mutations land via `Fixture::mutate` and
record `category_*` transitions; the change_log entries are
observability for tests asserting state moved (real Graph has no
`masterCategories/delta` endpoint, so v0 doesn't expose one
either). Tests in `tests/graph.rs`.

Reaction clear:
`DELETE .../messages/{id}/singleValueExtendedProperties/{propId}`,
served on both the `$batch` arm and the routed twin. The client
batches clears. An ordinary 404 eligible for absence inference settles
as already cleared. A 501 fails the item. The mock emits 404 for an
unknown message, an unmodelled property id, or a missing property.

Reply threading: the client's Graph draft create, draft update and send
carry In-Reply-To as `String 0x1042` (PidTagInReplyToId) and
References as `String 0x1039` (PidTagInternetReferences), since Graph
refuses the standard headers in `internetMessageHeaders`. The property
IS the header field (`src/graph/extended_properties.rs`): a read
returns the field from the assembled header block, so every message,
received and raw-bytes ones included, exposes its own; a JSON draft
create or a PATCH (routed or `$batch`) writes the value byte for byte
into `Email::in_reply_to` / `references`, so the draft and the Sent
copy its send files carry it on every surface; `DELETE
.../singleValueExtendedProperties/String%200x1042` clears it (404 when
absent). A value the renderer cannot reproduce exactly (control
character, blank, leading / trailing / repeated space, over one header
line) is refused 400, and a write or clear needs a structured draft
judged on the stored message (no `$draft`: 400
`ErrorInvalidPropertyUpdateSentMessage`; raw-MIME draft or raw JMAP
`header:` field: 400), never a 404 for a present property. A JSON
draft joins its parent's conversation at create when the reply headers
and subject match; PATCH keeps the conversation fixed. A Graph write
that changes a draft's content (content PATCH, threading write or
clear; `Email::same_content`) replaces the email under the Graph item
(`Fixture::replace_email_content`): Graph keeps addressing it by
`Email::graph_id` (the first id of the chain) and its delta / push see
one update (`RecordKind::GraphMessage` presences), while JMAP and Gmail
see the old id destroyed and a newly minted one created, and IMAP new
UIDs. The retired id is reserved for the run
(`Fixture::replaced_email_ids`, enforced through
`src/fixture/blob_ids.rs`). See `reference/ratatoskr-graph-surface.md`
§ "Reply threading" and § "Draft content identity".

Message reactions: per-email `reaction_type` / `reaction_count`
fixture slots project onto the `singleValueExtendedProperties`
read, selected by an `$expand=singleValueExtendedProperties($filter=
id eq '...' or id eq '...')` clause naming the real Graph property
ids `String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name
OwnerReactionType` and `Integer {41F28F13-83F4-4114-A584-EEDB5A6B0BFF}
Name ReactionsCount`. TWO request shapes reach the same projection:
the `$expand` above (single-message GET, folder message list,
`messages/delta`), and the nested property collection
`GET .../messages/{id}/singleValueExtendedProperties?$filter=...`,
which returns only `{ "@odata.context", "value": [...] }` and is THE
shape the consumer's reaction refresh drives - one sub-request per
message, chunked ~20 per `$batch`. Both the direct route and the
`$batch` sub-request path serve it. A reaction-only collection read for
a message with no reaction staged returns 200 with an empty collection.
The consumer's batch accounting routes any non-2xx into a failed lane and
refuses to read it as state, so an error there strands the cached
reaction instead of clearing it. An unset slot omits the
property entirely rather than emitting an empty value - "absent" is
how a removed reaction reads back, and it is a different state to
"present but empty". `value` is a string on both properties (Graph
types `singleValueLegacyExtendedProperty.value` as `String`
regardless of MAPI type). The `$expand` clause is split paren-aware,
so a sibling `attachments($select=a,b,c)` clause and the `or`-joined
filter both survive. Mid-run mutation rides the `email_reaction`
change-script op (set / partial-set / `clear = true`), which records
an `email_updated` transition so the change surfaces in the next
delta cycle. Property search and DELETE use the same fixture slots.
JSON draft create and message PATCH refuse reaction ids.
See `reference/ratatoskr-graph-surface.md`.

Groups: `/v1.0/groups` (list + single), `/v1.0/groups/{id}/members`
projecting each member-account as a `#microsoft.graph.user` (id,
displayName, mail, userPrincipalName populated from
`account.name`), plus `/v1.0/me/memberOf` (bearer-resolved) and
`/v1.0/users/{id}/memberOf` (path-resolved; `me` aliases the
bearer's primary). The OData type-cast twins the client's groups
surface drives are wired too: `/v1.0/groups/{id}/transitiveMembers`
(+ `/microsoft.graph.user`) and `/me`- / `/users/{id}`-`/memberOf/
microsoft.graph.group`. v0 has no nested groups, so
`transitiveMembers` equals the direct member set and both casts
are all-pass filters (members are always user-typed, memberOf
yields only group-typed objects); all four alias the plain
handlers. Groups are cross-account by nature - each
fixture `[[group]]` carries a `members = [...]` list of declared
account ids. The served Graph surface is read-only; fixture change scripts
can stage group_create, group_update, and group_destroy between reads without
advancing a mail delta or triggering push fan-out.

Catchall returns the Graph error envelope so unimplemented
resources are visibly out-of-scope.

OneDrive attachment hosting (`src/graph/drive.rs`, over
`src/cloud.rs`): `createUploadSession` under `/drive/root:/{path}:`
(only `conflictBehavior: rename`, resolved at commit), anonymous
ranged PUT / DELETE on the returned `uploadUrl` (202
`nextExpectedRanges`, 201 driveItem, 416 on a gap or differing
overlap), and `createLink`; `me` and `users/{id}` twins. Graph
`translateExchangeIds` (`src/graph/exchange_ids.rs`) converts restId
and ewsId per input for the prefix's account, and is what makes the
EWS mixed `MoveItem` and an EWS streaming `Subscribe` on mailbox
folders reachable. See `reference/ratatoskr-graph-surface.md`.

Google Drive attachment hosting (`src/gmail/drive.rs`) is co-mounted
on the Gmail listener rather than a listener of its own (whose
sentinel name the harness would reject): resumable session POST,
anonymous session PUT (308 `Range` resume) / DELETE (499), permissions,
`webViewLink`. A harness reaches it once ratatoskr points the client's
`drive_base` at the Gmail endpoint. See
`reference/ratatoskr-gmail-surface.md`.

Google Calendar v3: complete for v0. Sibling listener to Gmail
on `--gcal-port`. `GET /calendar/v3/users/me/calendarList` (id
+ summary + backgroundColor + primary + the fixture `access_role`,
which gates the write verbs: 403 on a reader calendar). Each event's
`etag` is its DAV record tag and PATCH / DELETE honour a strong
`If-Match` (412). `GET
/calendar/v3/calendars/{id}/events` with `syncToken` /
`pageToken` / `maxResults` paging, `nextSyncToken` emitted on
the final page only, unknown token returns HTTP 410
(`fullSyncRequired` reason - matches the substrings ratatoskr's
recovery checks for). `POST` / `PATCH` / `DELETE` and
`POST .../events/{id}/move?destination=` (Google `events.move`, id
kept, one `event_updated`) write through
`Fixture::mutate` and record `event_*` transitions parallel to
Graph / CalDAV / JMAP, so a Google-Calendar create surfaces in
a Graph `calendarView/delta` follow-up. Sentinel grows
`GCAL <port>`, which ratatoskr's harness maps to
`RATATOSKR_TEST_GCAL_ENDPOINT` (parallel to
`RATATOSKR_TEST_GMAIL_ENDPOINT`), the base the Google Calendar
client takes.

Google People API: complete for v0's contacts read + write-back path. Sibling
listener to Gmail (real People API lives on a different host).
`/v1/people/me/connections` (paged with `pageSize` / `pageToken` /
`syncToken` / `requestSyncToken`; tombstones via
`metadata.deleted`; `nextSyncToken` on final page only) +
`/v1/otherContacts` (pages `[[other_contact]]`) +
`GET /v1/otherContacts/{id}` + `GET /v1/people/{id}` (single
Person; the client drives this for `contact_get` and
the etag prefetch before `updateContact`, so without it both the
read and the write-back 404 - the `{id}:verb` custom-verb forms
still route to PATCH / DELETE). Sync-token recovery: an unknown
token returns 410 with the People error envelope, matching the
substrings ratatoskr's recovery path checks for ("syncToken").
A token matching the current fixture state returns an empty
delta + the same token. the client never sends a sync token; it
full-pages connections. A single contact is addressed as
`/v1/people/{id}[:verb]` (older callers percent-encoded
`people%2F{id}`); `fixture_contact_id` strips the `people/` prefix
in either form. Every Person-emitting route enforces its
`personFields` / `readMask` (required where Google requires it,
validated against the endpoint's vocabulary, 400 `INVALID_ARGUMENT`
otherwise), and the Google error envelope carries `error.status`.
`people:searchContacts` does phrase-prefix search at word boundaries,
cursorless. Writes store or refuse every field (`decode_write`):
labels (`type`), preferences (`sourcePrimary`, at most one per
field), addresses and every organization are stored, and a value the
fixture `Contact` cannot hold is a 400, never a silent drop.
`POST /v1/people:createContact` mints `mock-contact-<n>` in the
default contact folder and records `contact_created`;
`PATCH /v1/people/{id}:updateContact` writes only the
`updatePersonFields` selection, behind the CONTACT source etag (a
content hash, so it moves with any protocol's write; a mismatch is
400 `failedPrecondition`), and records `contact_updated`;
`:updateContactPhoto` stores the sniffed image bytes and
`:deleteContactPhoto` clears them (no etag precondition), the photo
read back as a `data:` URI `photos[].url`. Directory access is
`Fixture::directory_permitted` (`[[account]] directory`, else
whether the account has directory people): refused is 403, permitted
with no people an empty page. See
`reference/ratatoskr-people-surface.md`.
`DELETE /v1/people/{id}:deleteContact` (removes the contact and
records `contact_destroyed` so the next delta emits a
`metadata.deleted` tombstone). `GET /v1/contactGroups` (drives
the client's address-book listing) projects the fixture's
`[[contact_group]]` rows; `serialize_person` emits the per-Person
`memberships[]`. Catchall returns the People error
envelope. Mounted on `--people-port`; sentinel grows a
`PEOPLE <port>\n` line, which ratatoskr's harness maps to
`RATATOSKR_TEST_PEOPLE_ENDPOINT` (parallel to
`RATATOSKR_TEST_GMAIL_ENDPOINT`), the base the People client
takes.

Gmail: complete for v0's mail-sync path. `/gmail/v1/users/me/profile`
+ `/labels` (list, plus `create` / `patch` / `delete` for user-label CRUD
over one durable user label per `Label_<x>` id, `Fixture::gmail_labels`:
a roleless mailbox and a registered keyword both back the same id, a
keyword label outlives its last carrier, writes refuse an id the account
has no label for, and the label's `color` round-trips through
`labels.list`) + `/threads` (list paginated by `nextPageToken`, with
`q` search evaluated by `src/gmail/search.rs` - the Gmail operators
the client's search encoder builds, Gmail precedence, a thread matching
through any one message, anything unmodelled a 400 `invalidQuery`
naming the piece; Spam and Trash listed only under
`includeSpamTrash=true` or a query that opens them) + `/threads/{id}` (full MIME payload
projection of fixture emails into Gmail's nested mimePart shape) +
`/messages` (message-centric list - the Google account client
backfills via `messages.list`, not `threads`; same `q` search and
`t.<offset>` paging contract, `{id, threadId}` entries) +
`/messages/{id}?format=metadata|full|minimal|raw` (per-message
hydration; `metadata`/`full`/`minimal` reuse the thread surface's
`message_value` projection, `raw` drops `payload` for a top-level
base64url `raw` of the assembled RFC 822 bytes that the client's
`raw_bytes()` requires) +
`/history` (real incremental projection - `historyId` is the
per-account change-log counter + 1; the handler walks the account's
log and emits one record per transition newer than `startHistoryId`
that carries a change of a requested `historyTypes` type (a non-mail
transition - category, identity, calendar, contact - moves the
`historyId` but emits no record):
`email_created` -> `messagesAdded`, `email_destroyed` ->
`messagesDeleted`, and an updated email's label-set delta ->
`labelsAdded` / `labelsRemoved` with the precise moved labels. The
label delta (`email_label_changes`) is derived by `record_transition`
from each email's label set at the previous transition
(`Observed::emails`) and now, so every protocol's write reports it,
and is always MESSAGE-scoped, never thread-scoped, which is what lets a
consumer tell "one message of this thread changed" apart from
"every message in this thread changed". A step that deletes and
re-adds one id is cut into records sharing the transition id, so a
client draining adds before deletes per record still ends on the
live replacement. An evicted
`startHistoryId` 404s with `historyId` to trigger a full resync, and
so does one past the head) +
`/messages/{id}/attachments/{aid}` (attachment bytes) + the mutation verbs
(`POST /messages/{id}/modify` -> 200 + updated Message,
`POST /threads/{id}/modify` -> 200 + `GmailThread`,
`DELETE /threads/{id}` -> 204 permanent destroy,
`POST /messages/batchModify` + `/messages/batchDelete` -> 204).
The client's mutation pipeline splits on target: a
`MutationTarget::Message` goes to `messages/{id}/modify` and a
`MutationTarget::Thread` to `threads/{id}/modify` (`delete_thread`
issues `DELETE /threads/{id}` only for an already-trashed thread).
The client's bulk path uses `batchModify` for flag changes and moves,
and `batchDelete` for permanent deletion. Every modify form
plans the whole request under one write guard before committing
anything (`plan_patch`), then commits one transition per changed
message, so a refused thread or batch changes nothing and
`history.list` stays one-record-per-message as real Gmail does.
Every mutating path honours a COMBINED add-and-remove in one
request - the shape a bulk move drives, carrying destination and
source together - applying adds before removes so `add INBOX` +
`remove [SPAM, TRASH]` resolves to plain inbox membership. A patch
that would leave a message in no mailbox is an ARCHIVE and lands it
in the account's `role = "archive"` mailbox (Gmail All Mail, which
`gmail_label_ids` projects to no label); with no archive mailbox
declared, or with an `addLabelIds` naming an `INBOX`/`TRASH`/`SPAM`
container the fixture declares no role mailbox for, the patch is
rolled back whole and refused with `400 invalidArgument` rather
than silently producing a state the fixture loader would reject.
See the archive section of `reference/ratatoskr-gmail-surface.md`) +
`/settings/sendAs`
(list + per-address GET + PATCH). SendAs identities project from
fixture `[[send_as]]` rows (TOML) or Lua `send_as({...})` builder,
keyed `(account_id, send_as_email)`. List + GET scope to the
bearer-resolved account; PATCH does a sparse merge on
`displayName` / `replyToAddress` / `signature` / `isDefault` /
`treatAsAlias` (real Gmail's read-only `isPrimary` is silently
ignored on write; `isDefault: true` clears the other rows' flag).
The rows are the same sending identities JMAP `Identity` projects,
and every account carries a primary row for its own address
(authored, else appended by the loader), so the list is never empty. A PATCH that changes a
JMAP-visible field (`displayName` / `replyToAddress` / `signature`)
goes through `Fixture::mutate` with `identity_updated`, advancing the
account state; Gmail-only flags record nothing. Catchall returns Gmail error envelope. Module
structure leaves room for People-API contacts and Drive sibling
files.

Push surfaces share the fixture handle's `PushHub` in `src/push.rs`.
`Fixture::record_transition` stages one snapshot for each account log
that advances on a live write. Direct protocol writes, fixture steps,
raw mail deliveries and SMTP Sent filing use the same boundary. The
write guard releases the fixture lock before publishing the staged
snapshots in commit order. The announce path arms its hold before the
guard releases. Graph and Gmail HTTP delivery tasks run asynchronously
after dispatch.
Per protocol:
- JMAP: session advertises `urn:ietf:params:jmap:websocket`
  (`{ url: ws://.../jmap/ws, supportsPush: true }`). `GET /jmap/ws`
  upgrades (subprotocol `jmap`), resolves the bearer's account, and
  registers a push listener; on state advance the hub sends an
  RFC 8620 §7.1 `StateChange` text frame (`changed.<accountId>.{Email,
  Mailbox, Thread, EmailDelivery, [CalendarEvent], [ContactCard]}` all
  carrying the per-account state token). Ungated in v0 even under
  `[oauth] enforce`.
- Gmail: `POST /gmail/v1/users/me/watch` registers a Cloud Pub/Sub
  watch (topicName / labelIds) for the bearer's account and returns
  `{ historyId, expiration }`; `POST .../stop` cancels it (204). On
  a state advance whose per-account transition carries Gmail history
  (`Transition::carries_gmail_history`: a message added or deleted, or
  a label change), an account with an active watch gets a Pub/Sub push
  envelope (`message.data` = standard-base64 of `{ emailAddress,
  historyId }`) published onto the in-memory Pub/Sub sink and, if a
  push endpoint is registered, POSTed there.
- Graph: `POST /v1.0/subscriptions` echoes a `?validationToken=` as
  text/plain (validation handshake) or stores the subscription
  (resource / changeType / clientState / notificationUrl / expiration)
  in the hub; PATCH renews expiration, DELETE removes (204). An account
  transition sends each matching subscription one notification with all
  items matching its collection and change types in `value`, POSTed to
  its loopback notificationUrl. Graph and EWS use the same committed
  message memberships at both ends of the transition. Subscriptions
  are process-volatile (cleared
  by `POST /test/fixture/reset`), not fixture-backed, so they record no
  change-log transition. Each subscription's `resource` classifies into
  a `PushNamespace`: `personal` (`me/...`), `shared` (`users/{id}/...`,
  which also binds the subscription to that principal's account rather
  than the bearer's) or `public` (the org-wide public-folder tree).
  Public resources have no owning account and no per-account state
  token, so they are individually skipped at fan-out time - the
  personal / shared subscriptions on the same account still fire - and
  the skip is recorded on `GET /test/push/graph/excluded`.
- IMAP IDLE: `IDLE` is advertised in CAPABILITY and implemented
  (`src/imap.rs::cmd_idle`). A connection in the Selected state parks
  on `IDLE` and registers a waiter on the shared `PushHub`. On state
  advance, every idling connection on the touched account diffs its
  selected mailbox against the session's view (`Selection::view`: the
  UIDs it was told of, each with the modseq its flags were last
  reported at) and emits the unsolicited untagged responses (removals
  as `* VANISHED <uids>` once QRESYNC is enabled, else `* n EXPUNGE`
  highest-seq-first; `* n EXISTS` + `* n RECENT` for arrivals;
  `* n FETCH (UID FLAGS [MODSEQ])` for flag changes). The same diff
  runs once on IDLE entry, so a change between SELECT and IDLE is not
  lost. `DONE` ends the idle. The waiter carries no payload, so
  coalesced wakes still produce one correct diff. No observability
  log of its own (it is live wire transport only); assert via a live
  IMAP connection in tests.
- EWS streaming: `Subscribe` registers mailbox folders and event
  types for the bearer-resolved account. Account transitions stage
  item events from before/after mail memberships and folder-object events
  from before/after mailbox records. Top-level folders use a per-account
  root that Subscribe accepts as `msgfolderroot` or as its event handle.
  `GetStreamingEvents` validates the whole id list before draining
  any queues. See the EWS status section.
Observability: every emitted JMAP frame and Graph notification is
logged and every Pub/Sub message kept in a sink, exposed over
`GET /test/push/jmap`, `GET /test/push/graph`,
`GET /test/push/graph/excluded` (subscriptions a state advance
skipped, with the reason), `GET /test/push/subscriptions` (every
registered Graph subscription with its resolved namespace and whether
it emits), `GET /test/gmail/pubsub/messages` (+ `DELETE`),
`POST /test/gmail/pubsub/publish` (manual `{emailAddress, historyId}`
publish), and `POST /test/gmail/pubsub/push-endpoint`. Live transport
(WebSocket send, hand-rolled loopback HTTP POST) happens alongside the
log write. Integration tests in `tests/push.rs`.

Calendar recurrence (all four protocols, read + write): events
grow `recurrence_rule: Option<String>` (raw RFC 5545 RRULE value,
no `RRULE:` prefix), `recurrence_exdates: Vec<Timestamp>` and
`recurrence_rdates: Vec<Timestamp>` (RDATE inclusions) on the
canonical `Event`. A series is DTSTART, the rule's slots and every
inclusion (`Event::recurs` = a rule or an inclusion, the one "is this
a series" test); COUNT and UNTIL bound the rule alone. CalDAV and
Google carry inclusions as `RDATE` lines, JMAP as `{}`
`recurrenceOverrides` entries (written back the same way), and Graph
serves their occurrences, omitting the master pattern when an
inclusion is not one of its slots. Every write runs
`recurrence::check_series` on the merged record (inclusions at or
after DTSTART, whole seconds, never a fold's second side). Authoring uses `recurrence_rule` /
`recurrence_exdates` keys on TOML `[[event]]` and the Lua
change-script `event_create` op. Per-protocol projections (read +
write symmetric):
- CalDAV: emit `RRULE:` line plus one `EXDATE:` per excluded
  date; PUT parses the same back.
- Google Calendar v3: emit / parse a `recurrence: ["RRULE:...",
  "EXDATE:..."]` array on GET / POST / PATCH. `EXDATE;TZID=...`
  parameters are stripped.
- Microsoft Graph: translate between the parsed RRULE and a
  structured `recurrence: { pattern, range }` shape covering
  daily / weekly / absoluteMonthly / relativeMonthly /
  absoluteYearly patterns with noEnd / endDate / numbered range
  types. POST / PATCH parses the structured form back to an
  RRULE via the inverse translator; `recurrence: null` on PATCH
  clears the rule.
- JMAP JSCalendar: emit / parse a `recurrenceRules` array of
  `RecurrenceRule` objects (every RFC 5545 part the model holds;
  an unmodelled property is refused). `CalendarEvent/set` create
  + update accept the structured form; `recurrenceRules: null`
  on update clears. `recurrenceOverrides` carries exclusions
  (`{"excluded": true}`) and patches for edited instances.
`src/recurrence.rs` houses the shared `ParsedRule` plus
`format_rrule` (the write-side inverse) and the occurrence
expander every range read uses (Google `singleEvents=true`
instances, Graph `calendarView` occurrences, the JMAP and CalDAV
range matches). Google and Graph address an occurrence by the
instance id `{master}_{YYYYMMDDTHHMMSSZ}` of its generated slot:
GET serves it, DELETE adds an exclusion to the master, and a
PATCH (Graph also an RSVP) edits that occurrence alone.
Edited occurrences (`Event::overrides`, rules in
`src/recurrence/overrides.rs`) are sparse per-slot patches on the
master: a property the edit names is the occurrence's own, every
other one follows the master live. The expander serves an edited
occurrence at its effective time and never at its slot; Graph
projects it `type: exception`, Google with `originalStartTime` the
slot, CalDAV as a detached `RECURRENCE-ID` VEVENT, JMAP as a
`recurrenceOverrides` patch. `Event::settle_overrides` runs on every
event write and drops the edits and exclusions of slots a reshaped
series no longer generates. CalDAV PUT accepts a master with its
detached components. JMAP `CalendarEvent/set` accepts whole-map and
individual override entry writes. TOML and Lua can author edits at
fixture load and in change-script event creates and updates. Graph
projects a stored rule only when a pattern says the same series.

CalDAV: complete for v0's calendar-sync path. Discovery
(`PROPFIND /` -> principal -> calendar-home-set -> calendar
listing) follows ratatoskr's RFC 6764 walk; calendar listing
emits displayname / ctag / Apple calendar-color / the role's
privilege-set (event writes the role withholds are 403
`need-privileges`) / supported-calendar-component-set, plus the
`calendar-timezone` a MKCALENDAR submitted (its TZID becomes the
calendar zone that frames DATE values on REPORTs naming no
`C:timezone`). Event surface:
`PROPFIND` Depth=1 lists VEVENT resources; `GET <event>.ics`
returns the iCalendar body + ETag; `REPORT calendar-multiget`
batch-fetches by href list (status-only 404 for unknown hrefs);
`REPORT calendar-query` honours `<C:time-range>` on VEVENT and
`prop-filter` / `text-match` (the client's four event-search legs
for SUMMARY, DESCRIPTION, LOCATION and ATTENDEE)
judged per VEVENT of the served body, refusing unmodelled filter
shapes and collations with the named 403 rather than answering
unfiltered; `REPORT sync-collection` (RFC 6578) walks
`Fixture::event_delta_since` from the calendar's `sync-token`, a URI
binding the owning account's state to the owner, the calendar and
the fixture's reset epoch. Report rows carry only the requested
properties. REPORT bodies parse strictly (quick-xml, namespace
resolved) and dispatch on the root element. Members are scoped by
owner as well as calendar id, so a deleted calendar's retained events
never surface under another principal (MKCALENDAR of such an id by
another principal is 403).
Mutating verbs: `PUT` parses the VEVENT body (TZID zone stored; each
VALARM stored line for line and served back verbatim, its TRIGGER and
ACTION read for JMAP) and either creates or updates the matching fixture event under
`Fixture::mutate`, returning the new ETag only when the stored
projection is the body byte for byte, and
honouring `If-Match` (the strict shared matcher in
`src/caldav/etag.rs`: bare `*` requires existence; a quoted tag
requires byte-equality; mismatches return 412) and
`If-None-Match: *` (create-only). A PUT whose id is live at another
resource (another calendar or account) is refused 409, ahead of the
preconditions: a model limit, not RFC `no-uid-conflict` (which is
per collection) - the record id is the resource name and every
other surface and the change log address records by bare id, so a
second live record would collapse into the first. `MOVE` relocates
an event between two calendars of one principal as one in-place
calendar change recording `event_updated`. A confirmed MOVE refusal
with 405 or 501 lets the client attempt PUT followed by source cleanup.
An unmodelled verb answers 405 with `Allow`. The CardDAV listener
applies the same three rules to contacts. See
`reference/ratatoskr-caldav-surface.md` § "Mutations". `DELETE` removes
the event with the same If-Match semantics. Mutations land on
the change_log so a subsequent Graph `calendarView/delta`
observes the CalDAV write through the same `event_*` id sets.
ETags and CTags (CalDAV and CardDAV alike) are
`Fixture::dav_record_tag` / `dav_collection_tag`: reset epoch,
account, and the counter of the last transition touching the record
(or the collection or any member at either end), read from per-account
touch maps kept outside the bounded ring, so a validator never falls
back to an earlier value after eviction. `MKCALENDAR` on
`/calendars/{user}/{cal}/` parses optional `displayname` /
`calendar-color` props from the request body, creates the
fixture `Calendar` bound to the principal's account, and records
a `calendar_created` transition; Graph `/v1.0/me/calendars`
(live read) and JMAP `Calendar/changes` (delta walk via
`Fixture::jmap_changes`) both observe the write. Returns
405 on an existing calendar id and 404 under an unknown
principal. v0 explicitly does not implement PROPPATCH or ACLs.

The client looks up `current-user-principal`, then requests
`CALDAV:calendar-home-set` and both RFC 6638 scheduling properties
in one Depth 0 PROPFIND on that principal.
`CALDAV:calendar-user-address-set` (the `mailto:` of the account's
own address - the `Originator` of the outbox POST and the
`ATTENDEE` of the REPLY) and `CALDAV:schedule-outbox-URL`
(`/calendars/{user}/outbox/`) are selected independently. The
client offers RSVP when it has a scheduling address and an outbox
URL. A configured Basic login mailbox can supply the address if
the set is absent.

`[caldav] scheduling = false` stages the other branch: a plain
RFC 4791 store. An explicit request for either scheduling property
receives a 404 propstat, which the client excludes from discovery.
POST to the scheduling outbox returns 404 as well. The switch defaults
to enabled.
`fixtures/calendar-no-scheduling.toml` mirrors
`calendar-rsvp-small.toml` field for field so the advertised
scheduling is the only difference between them.
`POST` on the outbox captures the iTIP REPLY and records
`schedule_reply` / `originator` / `recipient` / `itip` in the request
log. Its HTTP 200 body defaults to empty. A fixture can set
`[caldav] schedule_response_xml` to stage recipient results. The inbox
and delivery to the organizer are outside the modeled surface.
`tests/caldav.rs` covers the combined discovery request with scheduling
enabled and disabled, and separate requests for individual properties.

EWS (Exchange Web Services SOAP + Autodiscover): complete for v0's
public-folder read path + streaming push (drives ratatoskr A5b).
Own listener (`--ews-port`; deliberately NO sentinel line, since
brokkr's sentinel reader rejects a protocol name it does not know
and an `EWS` line therefore fails the whole harness run before the
test process starts; brokkr would plumb
`RATATOSKR_TEST_EWS_ENDPOINT` and learn the name together) AND
merged into the Graph listener's router, because the
harness injects a fixed set of endpoint env vars with no EWS slot -
without the co-mount a harness run cannot reach the surface at all.
Each mount carries its own `base_url`, so the Autodiscover URLs
point back at whichever listener the request arrived on; the merged
routes sit outside Graph's bearer / log middleware, so the EWS router
carries its own bearer layer and both mounts enforce identically
under `[oauth] enforce` (bare 401 + `WWW-Authenticate: Bearer`; a
streaming subscription is then owner-only). SOAP over plain HTTP, every EWS response `text/xml`
wrapped in a `<s:Envelope>`. Autodiscover
(`/autodiscover/autodiscover.svc`): `GetUserSettings` returns
`ExternalEwsUrl` built from the mount's own base URL, so a
client that autodiscovers binds back to this process. POX
Autodiscover (`/autodiscover/autodiscover.xml`, plus the
capitalised spellings): the delegate / shared-mailbox discovery
channel - a bare (non-SOAP) `<Autodiscover>` document carrying the
requesting user's EXCH protocol block plus an
`<AlternativeMailboxes>` block projecting every declared account
other than the requesting one. EWS
operations (`/EWS/Exchange.asmx`, dispatched by operation local name
anywhere in the body, in a fixed priority order): `FindFolder` (Deep = whole tree,
Shallow = children of `publicfoldersroot` or a named `FolderId`;
emits FolderId + ChangeKey + ParentFolderId + FolderClass +
DisplayName + TotalCount + ChildFolderCount + EffectiveRights, the
last two fixture-driven per folder), `FindItem` (items in a folder;
`IdOnly` vs default Subject/DateTimeReceived/From shape; unknown
folder -> `ErrorFolderNotFound`), `GetItem` (per-id hydration -
HTML body when the fixture stages `body_html`, else text, plus
attachment metadata and HasAttachments; unknown
id degrades that message to `ErrorItemNotFound`, not the batch),
`GetAttachment` (attachment bytes base64 in `<t:Content>`, resolved
by AttachmentId alone - the loader enforces org-wide uniqueness of
public attachment blob ids; unknown id ->
`ErrorInvalidAttachmentId` per-item).
Public content reads require the owning folder's `Read` right.
`FindItem` checks it before selecting a projection. `GetItem` and
`GetAttachment` return `ErrorAccessDenied` per denied selector.
`FindFolder` and `GetFolder` expose the folder metadata and rights.
Backed by the org-wide `[[public_folder]]` / `[[public_item]]`
fixture tables (not account-scoped). Streaming lifecycle wired to
`PushHub`: `Subscribe` mints a `SubscriptionId` bound to the
bearer-resolved account and its requested folders and event types.
`GetStreamingEvents` drains each requested subscription once in
request order. A failed batch reports its failing ids and leaves
all queues intact. `Unsubscribe` drops the subscription and its queue.
`GetFolder` (per-id, the FindFolder folder shape plus the replica
list when `PropertyTag="0x6698"` is requested; the replica GUID
address resolves through Autodiscover `AutoDiscoverSMTPAddress` to
the public-folder mailbox, which `PublicFolderInformation` also
names). Public MAIL items are writable with the client's write set:
`UpdateItem` (IsRead, Flag, Categories; `NeverOverwrite` guarded by
the ChangeKey), `DeleteItem`, `MoveItem` (mints a never-reissued
`pubitem-N`, returned under `ReturnNewItemIds`), each per item with
the folder's `EffectiveRights` enforced (`ErrorAccessDenied`). An
item's `ChangeKey` is its id hash plus a write revision, so it moves
only when that item does and never returns to an old value. Writes
take the fixture write guard with no change-log transition (public
items belong to no account, and the client polls rather than subscribes
public folders); a deleted or moved-away item stays in
`public_items` retired, so its id stays reserved. `MoveItem` also
crosses between the public tree and a mailbox (the client's legs after
Graph `translateExchangeIds`): an `ItemId` / `ToFolderId` that is a
mailbox handle (`ews.` + hex of the REST id; public ids may not take
that prefix) names a mailbox message / folder. Mailbox to public makes
a `pubitem-N` that CARRIES the whole message and destroys the mailbox
copy as a mailbox-side transition; public to mailbox makes a
`mock-email-N` in the destination account from the carried message
(or the projection), keywords rebuilt from IsRead / Flag / categories
(a `$` category is refused), owner reaction and upload association
cleared; attachment ids are re-minted on both legs.
`[[autodiscover_redirect]]` rows stage SOAP `RedirectAddress` /
`RedirectUrl` and POX `redirectAddr` / `redirectUrl` answers; every
Autodiscover request goes through one handler that serves the
canonical paths plus any `/autodiscover/...` path a row names, picks
SOAP vs POX from the body, and answers settings where no row matches,
so a redirect target ends a chain. A `NewMailEvent` carries the
translated item and parent folder handles. A `MovedEvent` also
carries the previous parent folder handle. XML is hand-rolled (`src/ews/xml.rs`), caldav-style. No CreateItem, no
sync-delta, no mailbox-to-mailbox move, no NTLM / Basic auth.
`fixtures/ews-mixed-moves.toml` + `tests/ews_mixed.rs` cover the mixed
moves and redirects.
`fixtures/ews-public.toml` (POX alternatives, folder classes, an
item with an HTML body + attachment),
`fixtures/shared-rights.toml` (a read-only and a writable public
folder in one fixture) and `fixtures/ews-public-writes.toml` (one
folder per rights shape for the write surface, with a `.lua` twin
that pins the `public_folder` / `public_item` Lua builders) +
`tests/ews.rs` cover the surface. See
`reference/ratatoskr-ews-surface.md`.

Discovery (WebFinger / OIDC / autoconfig): complete for v0.
Mounted on the JMAP HTTP listener, unauthenticated (real
discovery is a public surface). Three suffixes share one
`/{*discovery_path}` catch-all that fans out by suffix match:
`/.well-known/webfinger` returns a JRD with `subject` echoed
from the `resource=` query param and `links[]` filtered by the
`rel=` query param when present; `/.well-known/openid-configuration`
returns the OIDC discovery document with path-relative endpoints
spliced into the listener base URL at emit time;
`/mail/config-v1.1.xml` returns the fixture-authored XML with
`${BASE}` substituted. Each shape has a `raw_body` /
`raw_content_type` escape hatch for negative tests (malformed
JRD, non-HTTPS href, issuer mismatch). The loader does NOT
enforce OIDC's issuer self-claim, so a fixture can stage a
deliberate mismatch and the route serves it verbatim - the
client (ratatoskr) is the one that checks. See
`reference/ratatoskr-discovery-surface.md`. Integration tests in
`tests/discovery.rs`.

Lua fixture loader: wired via [dellingr](https://crates.io/crates/dellingr),
a pure-Rust deterministic sandboxed Lua VM with cost-bounded
execution. The main entry point is `scenario::load(path)` which
dispatches by extension: `.lua` goes through `src/lua.rs` and
retains the dellingr `State` as a `Dispatcher` for reactive
callbacks; anything else parses as TOML and the dispatcher is
`None`. The legacy `fixture::load` keeps returning a bare `Fixture`
for tests that don't care about callbacks.

Static surface: `fixture`, `account`, `mailbox`, `email` builders
for hand-authored scenarios; `bulk_emails({ count, mailbox, seed,
start_at, interval_seconds, id_prefix })` for synthetic scale-test
fixtures; `bulk_threads({ count, mailbox, messages_per_thread, seed,
... })` for multi-message conversations with proper `In-Reply-To` /
`References` chaining; `bulk_mailboxes({ count, branching, seed,
id_prefix })` for breadth-first folder trees where mailbox `i` has
parent `(i-1)/branching` (deterministic, byte-stable across runs
at the same seed; templates in `src/templates.rs`).

Dynamic surface: scripts register callbacks via
`on(protocol, command, function)`; the protocol layer consults the
`Dispatcher` before generating its default response. The callback
receives a `req` table with `call_index` (1-based per (protocol,
command)) plus protocol-specific fields. Returning a table with
`{ status = "...", message = "..." }` overrides the response; `nil`
or no return = pass through.

A callback execution failure or rejected return skips the default
operation, logs the underlying error to stderr and returns a
protocol-specific refusal.
See `reference/fixture-format.md` § "Lua callback execution failures".

Control helpers callable both at script load and inside callbacks:
`wait(ms)` blocks the current dispatch turn (`std::thread::sleep`,
safe under the dispatcher mutex - other connections queue briefly
on the lock but unrelated protocol handling continues on other
tokio workers); `mock_done()` and `mock_fail("reason")` record a
`MockExit` signal that `Dispatcher::wait_for_exit` resolves on,
which `run.rs` races against `wait_for_signal()` to drive a
clean (`Done` -> exit 0) or fault (`Fail` -> reason on stderr,
non-zero exit) shutdown. First call wins, so a chatty script
can't override an earlier `mock_fail` with a later `mock_done`.

Wired across all five protocols. Per-protocol override semantics
for `Override::Tagged`:

- **IMAP** (`UID FETCH`): tagged response `<tag> <status> <message>`,
  no FETCH untagged emitted. Status is typically `NO`/`BAD`/`OK`.
- **JMAP** (any method): method-level error envelope -
  `("error", {"type": status, "description": message}, callId)`
  inside `methodResponses`.
- **Microsoft Graph** (`list_folders`, `get_folder`,
  `list_child_folders`, `list_messages`, `delta_messages` and other
  hooks): HTTP 400 with `{"error": {"code": status, "message": message}}`.
  Direct and batched message writes share the `patch_message`,
  `move_message` and `delete_message` hooks. A refusal in a batch
  is scoped to the sub-request.
  The `list_users` directory hook also maps
  `Authorization_RequestDenied` to HTTP 403 (see the Graph surface
  contract for the request fields).
- **Gmail** (every route but co-mounted Drive, reads and writes; the
  command names are listed in `reference/ratatoskr-gmail-surface.md`
  § "Lua hooks"): the Gmail error envelope with `message` as
  `error.message`; a quoted 4xx / 5xx status is the HTTP status,
  anything else is HTTP 400 with the status as the default
  `errors[0].reason`. An explicit Gmail-only `reason` sets that field
  independently. A malformed reason returns HTTP 500 `internalError`
  and logs a diagnostic to stderr. A write hook fires before any change,
  with the request's account and targets on `req`.
- **SMTP** (`MAIL`, `RCPT`, `DATA`, `DATA_END`, `AUTH`): wire response
  `<code> <message>\r\n` where `code` is parsed from the `status`
  field as a `u16` (e.g. `"452"` for rate-limited rejection,
  `"552"` for body-too-large, `"535"` for invalid credentials,
  `"454"` for temporary AUTH failure); non-numeric status falls
  back to `550`. The DATA body is not consumed when the override
  fires before `354`. The `AUTH` hook fires after the SASL
  response is read but before the connection binds an account;
  `req.payload` carries the mechanism name (`PLAIN`, `LOGIN`,
  `XOAUTH2`, `OAUTHBEARER`) so the script can fail selectively.
  The decoded SASL response is deliberately NOT passed to the
  callback - it carries credentials and the request log already
  redacts them. `DATA_END` fires after the payload is read and before
  the final reply (`req.payload` is the Message-ID); a reply override
  there logs the submission iff its code is 2xx. SMTP alone also
  honours `Override::Drop` (`{ action = "drop", record = <bool> }`):
  no reply, connection closed, and at `DATA_END` `record` (default
  true) decides whether the submission counts as received - the
  ambiguous ending a client's send reconciliation is tested against.
  See `reference/ratatoskr-smtp-surface.md` § "Fault injection".
  Under the opt-in fixture `[smtp] file_sent = true` (Lua
  `smtp({...})`), every submission that is logged - a recorded
  `DATA_END` drop included - is also filed byte for byte into the
  AUTH-bound account's Sent mailbox as one `email_create` transition
  through `test_admin::commit_step` (the `POST /test/email`
  transaction, with its push fan-out); the submission JSON carries the
  filed `sent_email_id`. See § "Filing into Sent (opt-in)".

Per-(protocol, command) `call_index` is a built-in `req` field;
protocol-specific extras (`uid_set`, `attrs`, `mailbox`, `folder`,
`thread_id`, `account_id`, `payload`) are populated where natural.
JMAP additionally surfaces `ids` as a 1-based Lua array of strings
when the call carries a string-typed `ids[]` (Mailbox/get,
Email/get); absent from `req` when the request omits the field.

`Dispatcher` is `Arc<Mutex<State>>`-shaped (dellingr 0.2 made
`State: Send`); the mutex covers brief synchronous Lua calls and is
never held across `.await`. Per-(protocol, command) call counts
are tracked alongside so `req.call_index` is strictly increasing.

Note: dellingr deliberately omits Lua's unparenthesized function-call
sugar, so builder calls in `.lua` fixtures are written
`mailbox({...})` not `mailbox{...}`. Also: `get_table_raw` called
via the public `State` API consumes the top key BEFORE checking
the table index, so passing a relative `i = -1` (which points at
the key, not the table) panics with an out-of-bounds on the
now-shifted stack. Capture the table's absolute index via
`state.get_top()` before pushing the key.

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
