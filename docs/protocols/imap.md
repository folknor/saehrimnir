# Ratatoskr's IMAP client surface

This document describes the IMAP behavior Sæhrimnir supports for
ratatoskr.

## Connection lifecycle

- The client connects with security mode `"tls"` (direct TLS),
  `"starttls"` (plain to upgrade) or `"none"` (plaintext).
- A server greeting line (`* OK ...`) is required; the client
  validates it, and on the STARTTLS path also checks the STARTTLS
  response for `OK`. The mock greets `* OK saehrimnir IMAP4rev1 ready`.
- The mock serves all three modes:
  - `"none"` and `"starttls"`: the plain IMAP listener (sentinel
    `IMAP`). Its pre-auth `CAPABILITY` reply appends `STARTTLS` to the
    advertised set; the client refuses to upgrade unless it sees it, and
    re-issues `CAPABILITY` after the handshake, which no longer lists
    it. `STARTTLS` replies `OK Begin TLS negotiation now` and the next
    byte is the TLS handshake; the connection stays Not Authenticated.
    It is `BAD` once encrypted or after authentication. Bytes the
    client pipelined after the `STARTTLS` line (already in the
    server's read buffer, so they would be read as if sent over TLS)
    get `* BYE` and a close instead of an upgrade. A plaintext client
    ignores the advertisement (the client upgrades only when its mode is
    `starttls`), and the post-auth `[CAPABILITY ...]` resp-texts on
    LOGIN / AUTHENTICATE never carry `STARTTLS`.
  - `"tls"`: the implicit-TLS listener, bound only under
    `--imaps-port` (sentinel `IMAPS`): handshake first, then the same
    greeting over TLS, never offering `STARTTLS`.
  - Both serve the one per-process self-signed certificate whose PEM
    the mock writes beside the readiness file; trusting it is the
    client's side. See `docs/orchestration.md`.
  - A handshake that has not completed within 10 seconds, or is
    interrupted by shutdown, drops the connection.
- No compression. The client sends `CAPABILITY`, then authenticates;
  QRESYNC negotiation also requires `ENABLE`.

## Authentication

- The client authenticates with LOGIN (password), XOAUTH2 or
  OAUTHBEARER, by its configured auth method.
- Every credential and method succeeds (no validation), but the
  credential's identity is parsed and matched against the fixture's
  declared `[[account]]`s. A match rebinds the connection's
  `account_id`; subsequent LIST /
  STATUS / SELECT / FETCH return only that account's mailboxes
  and messages, plus whatever other accounts share with it through
  the `#user/` namespace (see "Shared folders"). An unrecognised user (or no AUTH at all) keeps
  the connection on the fixture's primary account.
  - **LOGIN**: the (quoted) username arg is matched
    case-insensitively against `account.name` (unique
    case-insensitively, loader-enforced).
  - **AUTHENTICATE PLAIN**: base64 of `\0user\0pass`. `user` is
    matched as above.
  - **AUTHENTICATE LOGIN**: two prompts, `+ VXNlcm5hbWU6`
    (`Username:`) then `+ UGFzc3dvcmQ6` (`Password:`), each answered
    with one base64 line; under SASL-IR the username rides the
    command line and only the password is prompted for. The
    username is matched as above; the password fails only on the
    rejection sentinel, as for PLAIN. A `*` answer to either prompt
    cancels with a tagged `BAD`.
  - **AUTHENTICATE XOAUTH2 / OAUTHBEARER**: the `\x01`-separated
    SASL blob is scanned for `auth=Bearer <token>` (looked up in
    the OAuth `TokenStore`, same store the Google-family
    listeners use); if no bearer match, the `user=` field is
    tried instead. A token only matches when the fixture declares
    the account it was minted for (the same rule every HTTP
    listener applies, `oauth::declared_account_for_token`); a
    token bound to an undeclared id is treated like an unknown one.
- On a plaintext path the client's decision to send credentials is
  its own auth policy (an explicit allow-cleartext setting), not a
  capability probe; the mock never advertises `LOGINDISABLED`, so it
  accepts credentials over either transport.
- Advertised mechanisms: `CAPABILITY` (pre- and post-STARTTLS alike)
  lists `AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR`,
  every mechanism `AUTHENTICATE` completes, so a client that picks a
  SASL mechanism from the capability list does not have to fall back
  to the `LOGIN` command.

## Capabilities

The full advertised list, post-authentication and pre-STARTTLS alike
(`STARTTLS` is added only pre-auth on an unencrypted connection):
`IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR
IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL
APPENDLIMIT=26214400`.

- `IMAP4REV1` - baseline.
- `CONDSTORE` (RFC 4551) - enables HIGHESTMODSEQ in SELECT and the
  `CHANGEDSINCE` modifier in FETCH. Probed by the
  client's delta path.
- `QRESYNC` (RFC 7162) - efficient resync. The mock advertises
  `ENABLE` and `QRESYNC` in CAPABILITY and post-authentication
  capability responses. It answers `ENABLE QRESYNC` with
  `* ENABLED QRESYNC`.
- `NAMESPACE` (RFC 2342) - advertised and implemented. Returns the
  personal namespace (`("" "/")`), the other-users namespace
  (`("#user/" "/")`) that surfaces shared folders, and a NIL shared
  namespace. Drives ratatoskr's shared-folder (A5c) discovery. The
  other-users namespace is advertised only when the fixture can ever
  share a mailbox (`Fixture::imap_advertises_other_namespace`: any
  static `[[acl]]`, any change-script `acl_grant`, or a non-personal
  account); a personal-only fixture answers
  `* NAMESPACE (("" "/")) NIL NIL`, modelling the common
  personal-server shape where no `#user/` root exists.
- `ACL` (RFC 4314) - advertised; `MYRIGHTS` and `GETACL` implemented
  (read-only ACL surface, no SETACL/DELETEACL in v0).
- `MOVE` (RFC 6851) and `UIDPLUS` (RFC 4315) - `UID MOVE`, `COPYUID`,
  `APPENDUID` and `UID EXPUNGE`.

Also advertised:

- `STARTTLS` (RFC 3501 6.2.1) - only in the pre-auth `CAPABILITY`
  reply of an unencrypted connection. See "Connection lifecycle".

- `IDLE` (RFC 2177) - advertised in CAPABILITY and implemented. The
  shared fixture's account transition wakes an idling connection, which
  diffs the selected mailbox against the session's view (what SELECT
  and earlier IDLE reports told it) and emits, in this order: removals
  as `* VANISHED <uids>` once the connection has `ENABLE QRESYNC`d
  (RFC 7162 3.2.10.2, no `EARLIER`) and as `* n EXPUNGE` (highest
  sequence first) otherwise; arrivals as `* n EXISTS`; `* 0 RECENT`
  after membership changes; then `* n FETCH (UID u FLAGS (...))`
  for each known message whose
  modseq moved past what the session was last told, with `MODSEQ` once
  CONDSTORE is enabled. The same diff runs once on IDLE entry, so a
  change between SELECT and IDLE is reported at once rather than lost
  to the next wake; a UID the session was never told of is never
  reported gone. A message's flag baseline moves only when FLAGS are
  sent for it (SELECT, `UID FETCH ... FLAGS`, a non-silent `UID STORE`,
  IDLE): a `.SILENT` STORE leaves it, so an external change it did not
  overwrite still reaches the idler. Commands other than IDLE announce
  nothing unsolicited; their sequence numbers come from the live
  mailbox. See `src/imap.rs::cmd_idle`.

  The session model never assigns the `\Recent` flag, so the count
  is always zero on SELECT, EXAMINE, STATUS and IDLE. RFC 3501 7.3.2
  counts flagged messages. RFC 9051 deprecates the flag and response.

NOT advertised:

- `NOTIFY`, `COMPRESS`, `MULTIAPPEND`, `BINARY`,
  `XLIST` (Google extension; client falls back to LIST + attributes).
  Plain `APPEND` is base IMAP4rev1, not a capability, and is served
  (see "Mutation surface").
- `SPECIAL-USE` is not advertised; the per-folder attribute flags
  (`\Sent`, `\Trash`, etc.) are emitted on LIST regardless.

## Folder listing

- The client lists personal folders with `LIST "" "*"`.
- The client lists other-user and shared namespaces with
  `LIST "" "{prefix}*"` for each prefix from NAMESPACE. The mock serves the
  other-users prefix `#user/`: a `LIST "" "#user/*"` enumerates
  mailboxes other accounts have shared with the authenticated one
  (fixture `[[acl]]` grants), projected as `#user/<owner>/<path>`. A
  bare `LIST "" "*"` stays personal-only. See "Shared folders" below.
- A nonempty reference names a hierarchy level. LIST adds a trailing
  `/` if needed and matches the reference literally, treating a leading
  `/` in the relative pattern as the joining delimiter. A pattern
  beginning with `#user/` overrides the reference. Shared paths are
  considered only when the resulting search starts explicitly in
  `#user/`. An empty pattern reports the delimiter and the reference's
  advertised namespace root (`""` for personal, `#user/` for other users).
- In the pattern, `*` matches zero or more characters across delimiters
  and `%` matches zero or more characters within a level. A trailing
  `%` also returns matching levels inferred from visible descendants
  as `\Noselect` when they have no visible mailbox of their own.
- The Inbox role anchors the path `INBOX`, including for its
  descendants. Its stored parent still participates in ancestry
  checks. Other names join mailbox components with `/`. A component
  encodes a literal slash as `~2F` and a tilde as `~7E`. The root
  names `INBOX` without the Inbox role and `#user` carry the prefix
  `~00` to keep their addresses distinct. CREATE and RENAME take
  these same component spellings after modified UTF-7 decoding. Path
  matching folds ASCII case on the decoded path.
- Untagged response: `* LIST (attributes) "/" name`.
  - Attributes: RFC 6154 special-use flags (`\Sent`, `\Trash`,
    `\Drafts`, `\Junk`, ...) from the mailbox role; the client matches
    them case-insensitively and skips `\Noselect`.
  - Delimiter: `/`.
  - Name: modified UTF-7 (RFC 3501 sec 5.1.3). A literal ampersand is
    spelled `&-`.

## SELECT / EXAMINE / folder state

- The mock accepts `SELECT` (read-write) and `EXAMINE` (read-only).
  Both accept `(CONDSTORE)`, which enables CONDSTORE for the connection,
  and `(QRESYNC (<uidvalidity> <modseq> [<known-uids> [<seq-match-data>]]))`.
  A QRESYNC parameter before `ENABLE QRESYNC` returns `BAD` (RFC 7162
  3.2.3). The mock validates seq-match-data and computes VANISHED from
  UID history.
  The client uses `EXAMINE` for sync (with QRESYNC and known UIDs when
  it holds a baseline) and `SELECT` for mutations.
  `uidvalidity` and `modseq` must be non-zero and `modseq` at most
  2^63-1 (RFC 7162 section 7), and seq-match-data must be a
  `(<known-seqs> <known-uids>)` pair with no `*`, each set written as
  ascending, disjoint `lo:hi` ranges of non-zero numbers, the two
  naming the same number of messages (RFC 7162 3.2.5.2 pairs them by
  their Nth members). That canonical form is the mock's accepted
  subset; anything else is `BAD`. The optional
  known-UID set bounds both VANISHED and the changed-message FETCHes;
  and a `uidvalidity` other than the mailbox's current one suppresses
  both entirely (RFC 7162 3.2.5.1: the client's UIDs belong to a
  previous incarnation).
  An unknown select-param or any trailing junk replies `BAD`.
- A SELECT / EXAMINE issued while a mailbox is selected closes it
  first and says so with `* OK [CLOSED] previous mailbox closed`
  before anything else it sends, even when the new mailbox then fails
  to open (RFC 7162 3.2.11); it delimits the previous selection's rows from
  the new one's.
- Untagged responses parsed, in any order, until the tagged OK:
  - `* <n> EXISTS` - total messages.
  - `* OK [UIDVALIDITY <u32>]` - folder identity. Value: `Fixture::imap_uidvalidity`, see "Mailbox
    incarnations" below.
  - `* OK [UIDNEXT <u32>]` - predicted next UID.
  - `* 0 RECENT` - always zero: the mock never sets `\Recent`.
  - `* OK [HIGHESTMODSEQ <u64>]` - required for CONDSTORE/QRESYNC
    paths. Value: `Fixture::imap_highestmodseq`
    = the per-account change counter plus one, so it is `1` on a
    never-mutated fixture and advances on every mutation. It is
    account-wide by design, not per mailbox: it is always `>=` every
    message `MODSEQ` in the mailbox and moves on every change to it,
    expunges included, so no client misses a change; a change
    elsewhere in the account only costs an empty `CHANGEDSINCE`
    recheck (and lets a grantee see the owner's account activity
    timing through a shared mailbox's value).
  - `* VANISHED (EARLIER) <uids>` - emitted only when the client
    opened with a `(QRESYNC (...))` parameter. Lists UIDs whose
    history slot has retired to `None` (expunged / moved out /
    destroyed), bounded to the client's known-UID set when supplied.
  - `* <seq> FETCH (UID <u> FLAGS (...) MODSEQ (<m>))` - after the
    VANISHED, one per live message whose `MODSEQ` is above the
    parameter's `modseq` (the filter `UID FETCH (CHANGEDSINCE)`
    applies), numbered in the mailbox as it now is (RFC 7162 3.2.5.1).
    The client's QRESYNC walk reads these as changed messages; without
    them a flag-only change on a UID it already holds is never seen on
    that path (arrivals reconcile through EXISTS and `UID SEARCH ALL`,
    expunges through VANISHED). Modseq is kept per email, not per
    mailbox copy, so a change to one mailbox's copy also reports the
    others: an over-report, never a miss.
  - `* FLAGS (\Seen \Flagged \Draft ...)` - supported flags.
  - `* OK [PERMANENTFLAGS (\Seen \Flagged \* ...)]` - flags clients
    can set/create. The `\*` token signals custom-keyword support
    (`Flag::MayCreate` in `client/mod.rs`). Derived from the rights the
    session holds on the mailbox (RFC 4314 section 4): `\Seen` with
    `s`, `\Deleted` with `t`, `\Flagged` / `\Draft` / `\Answered` and
    `\*` with `w`. A personal mailbox (owner rights) lists all of
    them; an `EXAMINE` lists none (`PERMANENTFLAGS ()`).
- `EXAMINE` opens the same mailbox read-only (RFC 3501 6.3.2) and
  completes `OK [READ-ONLY] EXAMINE completed` whatever the rights.
  Every write on the selection - `UID STORE`, `UID EXPUNGE`, `UID MOVE`
  (into the selection itself too) - is refused with
  `NO [READ-ONLY] <cmd> not permitted on a read-only (EXAMINE)
  selection` and changes nothing. `UID COPY` writes only its target, so
  it is not refused.
- `SELECT`, `EXAMINE` and `STATUS` need the read right `r` (RFC 4314
  section 4). Personal mailboxes always have it; a shared grant
  without it answers `NO [NOPERM] <cmd> requires the read right
  (requires "r", holds "...")`. Any failed SELECT / EXAMINE leaves the
  connection with nothing selected.
- `STATUS` resolves a name exactly as `SELECT` does, personal or
  `#user/<owner>/<path>`, and reports a shared mailbox's counts and
  `HIGHESTMODSEQ` from its owner's account, echoing the canonical
  path. Resolution and every reported value come from one fixture
  read.

## Inventory and message FETCH

The client's inventory issues `UID FETCH <set> (UID FLAGS ENVELOPE
RFC822.SIZE MODSEQ)` (`MODSEQ` because the mock reports a nonzero
`HIGHESTMODSEQ`). It requests native thread attributes only on servers
advertising `OBJECTID` or `X-GM-EXT-1`; the mock advertises neither.

The mock serves one FETCH row per matched UID; batch size is the
client's UID set. The mock also supports
`INTERNALDATE` for the server timestamp and `BODY.PEEK[]` for the
whole RFC 822 message without setting `\Seen`. A transcript can combine them as
`UID FETCH 1:* (UID FLAGS INTERNALDATE BODY.PEEK[])`.

- `ENVELOPE` (RFC 3501 7.4.2) must parse and emit - the client reads
  sender, subject and date from it for inventory. `src/imap.rs`
  serves it via `render_envelope`.
- The mock emits a nonzero per-message `MODSEQ (<n>)`.
  `Fixture::email_modseq` resolves to
  the change-log counter of the email's last create/update plus one
  (baseline 1 for an email untouched since load). It is kept per
  account outside the bounded transition ring, so it never falls
  back to the baseline when the change that set it is evicted. On a never-mutated
  fixture every message reports `MODSEQ (1)`, matching the baseline
  `HIGHESTMODSEQ 1`; after a mutation the touched message's modseq
  advances. When `CHANGEDSINCE` is present the mock also auto-appends
  `MODSEQ` to the response even if the client did not list it
  (RFC 7162 3.1.4.1).
- The client's raw body read is a `UID FETCH <uid> (BODY.PEEK[]<offset.count>)`
  in chunks (the first is `<0.4194304>`), answered by `BODY[]<offset>`
  data. The client also uses whole-message `BODY.PEEK[]` reads. The
  request can omit the `UID` item, and the client keys
  each response on its UID: a response without one counts as "no
  answer for that UID", which it reports as a missing message (an
  expunged message). RFC 3501 6.4.8 / RFC 9051 6.4.9 require the UID
  data item in every FETCH response a UID command causes, so the mock
  always emits `UID` first, listed or not.
- A session with QRESYNC enabled can request the VANISHED modifier,
  `(CHANGEDSINCE <n> VANISHED)` (RFC 7162 3.2.6). The mock
  answers expunged UIDs in the set with `* VANISHED (EARLIER) <uids>`
  ahead of the FETCH responses (it keeps no per-expunge modseq, so it
  over-reports every retired slot in the set, which the RFC permits).
  VANISHED without QRESYNC enabled replies `BAD`. Likewise `UID
  EXPUNGE` under QRESYNC reports `* VANISHED <uids>` rather than
  `* <seq> EXPUNGE` (RFC 7162 3.2.10), and when it removed anything
  its tagged OK carries `[HIGHESTMODSEQ <n>]` (RFC 7162 3.2.9; the
  same account-wide value `UID MOVE` reports).

An unknown FETCH attr makes `parse_fetch_attrs` return `None` and the
whole `UID FETCH` replies `BAD`, so every attribute the client's
inventory FETCH names must be parsed.

### Message bodies

A structured email's bytes come from the one MIME tree in
`src/mime.rs`, shared with the Gmail payload (and, through
`assembled_rfc822`, Graph `$value` and the JMAP `blob-<id>` download):
a text/plain leaf, a text/html leaf, or `multipart/alternative` of
plain then HTML when both are stored, nested as the first child of
`multipart/mixed` when the email has attachments. Every multipart's
boundary (`=_saehrimnir_<24 hex>_=`) is minted bottom-up from a
SHA-256 of its subtype and rendered children, never an id, and
re-minted until no child contains its delimiter; so two messages with
the same content render the same bytes. `BODYSTRUCTURE` mirrors the
tree (each multipart with its own `BOUNDARY`), and `BODY[section]` /
`BODY[section.MIME]` take dotted paths (`1`, `1.2`): a leaf's section
is its transfer-encoded payload, a nested multipart's its framed body,
and for a single-leaf message `1` is the body itself. A path the tree
does not hold answers `NIL`. The client hydrates through `BODY.PEEK[]`
and reads `BODYSTRUCTURE` for its attachment search filter. Parsed RFC 822 mail uses the
same part tree with its original MIME boundaries, transfer encodings
and part slices. The opaque `body_raw_bytes` fixture override
answers `BODYSTRUCTURE` with one text/plain leaf and only section `1`
(see `docs/fixture-format.md`).

Top-level `BODY[HEADER.FIELDS (Name ...)]` and
`BODY[HEADER.FIELDS.NOT (Name ...)]` select or omit case-insensitive
header names, each an atom, a quoted string or a literal. They preserve
field order, repeated fields and folded lines. The response echoes the
names upper-cased, as atoms where they fit and as strings otherwise.
The `BODY.PEEK` forms return the same section names and bytes.

Every header fetch (`BODY[HEADER]`, the `HEADER.FIELDS` forms,
`RFC822.HEADER` and `BODY[section.MIME]`) includes the blank line that
ends the header block (RFC 9051 section 6.4.5), so `BODY[HEADER]`
followed by `BODY[TEXT]` is exactly `BODY[]`. A raw message with no
blank line has none to include.

Every supported `BODY[...]` and `BODY.PEEK[...]` section accepts
`<offset.count>` (RFC 3501 sections 6.4.5 and 9). The offset is a
zero-based unsigned 32-bit octet position and the count is a positive
unsigned 32-bit decimal with a nonzero first digit. The response names
the requested origin as `BODY[section]<offset>` and serves up to
`count` octets of that section's usual bytes. Offsets at or beyond EOF
yield a zero-length literal. A missing MIME section yields `NIL` under
the requested section and origin. Malformed ranges and partial suffixes
on `RFC822` aliases cause `BAD`. The mock returns `RFC822`,
`RFC822.HEADER` and `RFC822.TEXT` under their own response names, with
the same literal bytes as `BODY[]`, `BODY[HEADER]` and `BODY[TEXT]`,
respectively. A FETCH can request both names for a section.

## Message fetching - delta / CONDSTORE

- The client's UID poller enumerates new UIDs in bounded windows
  with `UID SEARCH UID <lo>:<hi>`.
- CONDSTORE delta uses `UID FETCH 1:* (UID FLAGS MODSEQ) (CHANGEDSINCE
  <modseq>)`. The mock keeps messages whose modseq exceeds the given
  value. The basic flag sweep fetches `(UID FLAGS)` in batches.
- A QRESYNC delta reads changed FETCH rows and earlier removals from
  `SELECT (QRESYNC (...))`. The account-level delta does not issue a
  second FETCH with `VANISHED`.
- A QRESYNC walk uses `UID SEARCH ALL` when the updated baseline count
  differs from `EXISTS`. The search enumerates the live UIDs for the
  membership diff.

## Search / UID SEARCH

The client uses these UID SEARCH criteria:

- `ALL` enumerates live UIDs and is also the default message filter.
  `UID <set>` covers numeric polling windows, subdivided inventory
  searches and existence checks for a set of individual UIDs.
- Message filters compile `FROM`, `SUBJECT`, `BODY`, `KEYWORD <atom>`
  and the unquoted dates `SENTSINCE` and `SENTBEFORE`. A recipient
  filter expands to `OR (TO "x") (OR (CC "x") (BCC "x"))`. Compound
  filters use nested `NOT`, `OR` and parenthesised groups. The caller
  can also supply raw criteria. Attachment filters get candidate
  UIDs through SEARCH and inspect `BODYSTRUCTURE`.
- The mock advertises `UIDPLUS`, so `UID EXPUNGE` is available. ESEARCH
  (`RETURN (MAX)`), `THREADID` / `X-GM-THRID` and `UID THREAD` are not
  advertised and not served.

The mock parses the RFC 3501 6.4.4 grammar: an optional
`CHARSET <astring>` (`US-ASCII` / `UTF-8`; any other is
`NO [BADCHARSET (US-ASCII UTF-8)]`) then one or more keys, AND-ed, with
`NOT`, `OR` and parenthesised lists nesting. Keys: `ALL`, `OLD` (=
ALL), `NEW` / `RECENT` (match nothing: the mock reports no `\Recent`),
`ANSWERED` / `DELETED` / `DRAFT` / `FLAGGED` / `SEEN` and their `UN`
forms, `KEYWORD` / `UNKEYWORD`, `FROM` / `TO` / `CC` / `BCC` /
`SUBJECT` / `HEADER <field> <string>`, `BODY`, `TEXT`, `BEFORE` /
`ON` / `SINCE`, `SENTBEFORE` / `SENTON` / `SENTSINCE`, `LARGER` /
`SMALLER`, `UID <set>` and a bare `<sequence-set>`. Unknown keys, a
missing operand and an empty criteria list are `BAD`. A string operand
may be a client literal (`{n}`, see "Wire format strictness"). The
client uses literals for typed operands with control characters and
for non-ASCII operands in ASCII mode. Every content key reads the
assembled RFC 822 bytes `UID FETCH BODY[]` serves (raw-bytes fixtures
included): header
keys match a case-insensitive substring of the unfolded field value
(an empty string matches any message carrying the field), `BODY` the
body, `TEXT` the whole message, `LARGER` / `SMALLER` its
`RFC822.SIZE`; no MIME or RFC 2047 decoding is applied. `BEFORE` /
`ON` / `SINCE` compare INTERNALDATE as a UTC date, the `SENT*` keys the
`Date:` header's own date (no parseable `Date:`, no match). A bare set
names SEQUENCE numbers even under `UID SEARCH` (its `*` is the last
sequence number); only `UID <set>` names UIDs (its `*` is the last
live UID, the sequence-set rule below). Every number in a set is
non-zero. The response always lists UIDs.

Response: untagged `* SEARCH uid1 uid2 ...` (space-separated, may be
empty). The mock emits them in ascending UID order.

## State persistence

Every mailbox reports
UIDVALIDITY 1 unless it is a recreated incarnation or had its UID
space reset by the change script (both below), and the
mock derives HIGHESTMODSEQ from the per-account change counter
(`Fixture::imap_highestmodseq` = counter + 1), so each mutation that
bumps the account's log (JMAP `Email/set`, IMAP `UID STORE`/`COPY`/
`EXPUNGE`, change-script `email_*` ops) advances HIGHESTMODSEQ, and
the per-message `MODSEQ` (`Fixture::email_modseq`) reflects each
email's own last-change counter. A never-mutated fixture still
reports `HIGHESTMODSEQ 1` / `MODSEQ (1)`, so byte-stable baseline
snapshots are unchanged.

UID stability (RFC 3501 §2.3.1.1): once assigned, a UID never
refers to a different message in the same `(UIDVALIDITY, mailbox)`
pair. The mock honours this by tracking
`Fixture::mailbox_uid_history`: an insertion-ordered list of email
ids per mailbox. Each new addition (load-time email declaration,
JMAP `Email/set` create, change-script `EmailCreate`, `UID COPY`,
`Email/set` mailboxIds add, change-script `EmailMove`) gets the
next UID; deletions / moves-out flip the slot to a tombstone but
the slot is NEVER reclaimed within one UIDVALIDITY. UIDNEXT (=
history.len() + 1) only grows while the UIDVALIDITY holds. A mailbox
that stays live gets a smaller UIDNEXT only from a UID-space reset,
which moves the UIDVALIDITY with it (see "UID-space reset" below); a
recreated mailbox starts a fresh UID space under its own new
UIDVALIDITY ("Mailbox incarnations"). A delete or
move therefore never shifts a sibling's UID.

### Mailbox incarnations

A mailbox deleted and recreated under the same name must not let old
`(UIDVALIDITY, UID)` names resolve (RFC 3501 2.3.1.1). The wire-visible
rules (the ledger is `MailboxIncarnations` in `src/fixture.rs`):

- A mailbox that leaves a path (destroyed, renamed or re-parented away,
  including through a parent's rename) records the UIDVALIDITY it held
  against that path. Any later arrival at the path reports a value above
  the path's high-water mark; a never-occupied path starts at 1.
- A reissued mailbox id also reports a value above its last one. IMAP
  `CREATE` after `DELETE` mints a new id, so it is a recreate by path.
  Only a change script that authors a destroyed id again reuses an id:
  the destroyed mailbox's UID history is dropped and UIDs restart at 1,
  except when destroyed and recreated in one transition, where UIDs
  continue past the old ones.
- An ordinary RENAME keeps the mailbox's UIDs. A RENAME whose
  destination parent is the source or one of its descendants is a
  tagged `NO` and changes nothing.
- RENAME INBOX creates the destination mailbox and moves the INBOX
  messages there in source UID order with new destination UIDs. INBOX
  keeps its identity, UIDVALIDITY, UIDNEXT and children, its old UIDs
  are retired, and each moved message keeps its other-mailbox
  memberships.
- `STATUS (UIDVALIDITY)`, the SELECT / EXAMINE `[UIDVALIDITY]` code and
  `COPYUID` all report the same value.
- `POST /test/fixture/reset` rewinds the ledger with the fixture.

### UID-space reset

The change script's `mailbox_reset_uids` op (see
`docs/fixture-format.md`) models a server that rebuilds its index:
same mailbox, new UIDVALIDITY (one above the higher of its own and the
highest ever held at its path), live messages renumbered from 1 in their
order, UIDNEXT n + 1. A QRESYNC SELECT naming the old UIDVALIDITY is
ignored (RFC 7162 3.2.5.1), so no VANISHED spans the reset. Per-message
MODSEQ is untouched. The step commits atomically, and the owner's state
token advances, waking push and IDLE.

### Stale sessions and rewinds

A session whose selected mailbox stops being the incarnation its SELECT
announced (UIDVALIDITY advanced, mailbox deleted, or a
`POST /test/fixture/reset` rewind) is ended with
`* BYE selected mailbox changed incarnation` and closed (RFC 2683
3.4.3). The check runs before every command, NOOP included, and again
under the fixture guard each UID-resolving command uses; an idling
session is closed on the wake the change sends. A session with nothing
selected is left open. A rewind is caught even when it leaves
UIDVALIDITY unchanged (the usual case: still 1). See `src/imap.rs`
module docs for the mechanism.

Across sessions the rewind is by default NOT an incarnation change: the
baseline returns with its original UIDVALIDITYs, so post-reset
transcripts match a fresh process. A client that reconnects holding its
pre-reset UID cache would then see expunged UIDs return under the same
UIDVALIDITY, so a harness must quiesce its consumer, clear its sync
state, reset, then resume. With the opt-in `--uidvalidity-epoch`
(`docs/orchestration.md`) every reported UIDVALIDITY is the ledger
value plus the epoch, and reset moves the epoch to the run's high-water
mark, so each rewound mailbox is a new incarnation a reconnecting client
detects. If that would exceed `u32::MAX`, reset returns HTTP 409 and
leaves the running state intact.

## CONDSTORE enablement

RFC 7162 3.1: the connection latches CONDSTORE-enabled on any of
`ENABLE CONDSTORE`, `ENABLE QRESYNC`, `SELECT` / `EXAMINE` with
`(CONDSTORE)` or `(QRESYNC ...)`, a `UID FETCH` naming `MODSEQ` or
carrying `CHANGEDSINCE`, a `UID STORE` carrying `UNCHANGEDSINCE`, or a
`STATUS` asking for `HIGHESTMODSEQ`. Once enabled, every untagged
FETCH a `UID STORE` causes carries `MODSEQ (<n>)` after `FLAGS`, and a
`.SILENT` store still emits `* <seq> FETCH (UID <uid> MODSEQ (<n>))`.
A connection that never enables CONDSTORE gets no per-message MODSEQ
it did not ask for.
Solicited `UID FETCH` responses are unaffected: they carry MODSEQ when
it is requested or `CHANGEDSINCE` is present, as before. `UID SEARCH`
has no `MODSEQ` criterion in the mock, so it is not an enabler here.

## Wire format strictness

- Keywords (commands, capabilities, flags) are case-insensitive.
- Untagged responses can arrive in any order between command tag and
  tagged OK.
- The client parser accepts both quoted-string and literal-string
  forms in server responses. The mock writes an astring as a quoted
  string unless it is non-ASCII or holds CR / LF, which go out as
  literals (`imap_astring`); message bodies go out as literals.
- Mailbox operands (including LIST reference and pattern) are decoded
  from canonical modified UTF-7 after string framing and before path
  lookup or matching. Invalid encodings receive tagged `BAD`.
  LIST, STATUS, MYRIGHTS and ACL emit the projected mailbox path in
  modified UTF-7 as a quoted string. LOGIN credentials and ACL
  identifiers use ordinary astring framing.
- Client-sent literals (RFC 3501 4.3) are read by octet count wherever
  the grammar takes a string: every astring argument (LOGIN, SELECT,
  LIST, CREATE, RENAME, DELETE, STATUS, MYRIGHTS, GETACL, the COPY /
  MOVE target and the APPEND mailbox) and every SEARCH string operand. A synchronizing `{n}`
  is answered `+ Ready for literal data` before its octets are read.
  The client's command writer sends a literal for any string it cannot
  quote. One command may occupy at most 1 MiB, lines and literals
  together: a `{n}` past that is refused with a tagged `BAD` instead
  of `+`, so the client sends nothing; a line past it closes the
  connection with `* BYE`, since it cannot be skipped. With `LITERAL+`
  or `LITERAL-` enabled for the current authentication phase, `{n+}`
  takes the same literal without a continuation. `LITERAL-` limits
  each non-synchronizing literal to 4096 octets (RFC 7888). The mock
  consumes refused non-synchronizing literals within its framing limits
  and replies with tagged `BAD`, including `[TOOBIG]` for an APPEND
  that exceeds the LITERAL- limit. An oversized literal beyond the
  framing limits closes the connection with `* BYE [TOOBIG]`.
  The mock reads commands as UTF-8 (a
  supported-subset choice, not byte-faithful literal support): a line
  or literal that is not is a tagged `BAD` after the command is framed,
  so the next command is read in step.
- All lines end `\r\n`.
- The client decodes the structured NAMESPACE response before listing
  foreign namespace prefixes. See "Shared folders".

## Mutation surface

`UID STORE`, `UID COPY`, `UID MOVE` and `UID EXPUNGE` are persistent:
each records a transition, so the change shows up in every other
protocol's change feed on the same fixture.

- `UID STORE <set> <flag-op> <flags>` mutates `Email::keywords`
  for every matched message. IMAP wire flags map to fixture
  keywords (`\Seen` -> `$seen`, `\Flagged` -> `$flagged`,
  `\Draft` -> `$draft`, `\Answered` -> `$answered`, `\Deleted`
  -> `$deleted`; custom tokens pass through). `+FLAGS` /
  `-FLAGS` / `FLAGS` (replace) all supported, plus `.SILENT`.
  Each touched email is recorded as `email_updated` in the
  resulting transition. The set is resolved through the mailbox's
  UID history (like `UID FETCH`), and each untagged response is
  `* <seq> FETCH (UID <uid> ...)` with the real sequence number.
- `UID STORE <set> (UNCHANGEDSINCE <modseq>) <flag-op> <flags>`
  (RFC 7162 3.1.3) sets a guard for the command.   A message whose `email_modseq` exceeds the value is left untouched
  and named in a tagged `OK [MODIFIED <uids>]`. The modifier enables
  CONDSTORE, and with CONDSTORE enabled (see "CONDSTORE enablement")
  every applied message reports its new `MODSEQ`, even under `.SILENT`
  (which then suppresses only `FLAGS`). Any other
  store modifier replies `BAD`.
- Every command (FETCH, STORE, SEARCH, COPY, MOVE, EXPUNGE, the
  SELECT / STATUS counts and the IDLE diff) resolves UIDs and
  sequence numbers against one live view of the mailbox: UID-history
  slots holding an email that is live in the selection's owner
  account and still lists the mailbox, numbered after that filter. A
  UID and a sequence number therefore name the same message on every
  command of a connection.
- `UID COPY <set> <mailbox>` into a mailbox of the selection's own
  owner adds the target mailbox id to each matched email's
  `mailbox_ids[]`; a target of another owner gets a new message
  instead (next bullet). The source mailbox keeps the
  email and its UID; the copy appears in the target with that
  mailbox's local sequence numbering. Unknown target -> `NO
  [TRYCREATE]`; shared (`#user/...`) targets and the rights checks
  are under "Shared folders". The tagged OK carries
  `[COPYUID <target uidvalidity> <src uids> <dst uids>]` (RFC 4315)
  pairing, in ascending source-UID order, each message that gained a
  slot in the target. For a same-owner copy, a message already in the
  target - a re-copy, or
  a copy into the selected mailbox itself - is a no-op: the model
  cannot make the distinct second message real IMAP would, so no UID
  was assigned and it is left out of the pairs (never reported at the
  UID it already had). A COPY that assigned nothing is a bare
  `OK UID COPY completed`.
- Within one owner a copy is that membership add on the same `Email`,
  so its flags stay shared by every mailbox holding it: the
  Gmail-shaped model JMAP keywords and Gmail labels project, and a
  deliberate departure from IMAP COPY, which makes an independent
  message whose flags RFC 4314 filters by the target's rights. A
  target owned by ANOTHER account (see "Shared folders") is the one
  place a membership add cannot represent the copy, so there COPY and
  MOVE mint a new message: a fresh never-reissued id in the target's
  account, the source's content and INTERNALDATE, only the flags the
  caller could STORE on the target, threading within the target
  account, and attachment blob ids prefixed with the new id. Multipart
  boundaries derive from content alone (see "Message bodies"), so the
  copy's `BODY[]` is byte-equal to the source's.
- `APPEND <mailbox> [(<flags>)] ["<date-time>"] <literal>` files one
  message (the client files a draft as `(\Draft)` into Drafts, a sent message
  as `(\Seen)` into Sent). The target resolves for the authenticated
  account, personal or `#user/`, in Authenticated or Selected state
  (an `EXAMINE` selection included); unknown -> `NO [TRYCREATE]`, a
  revoked shared path -> `NO [NOPERM] APPEND target ... access
  revoked`, no `i` -> `NO [NOPERM]`. The message is projected by
  `Email::from_raw_rfc822` into the target's owning account (fresh id,
  flags filtered as for a cross-owner copy, INTERNALDATE from the
  argument or else the fixture's delivery anchor, server threading),
  one `email_created` transition, and the tagged OK carries
  `[APPENDUID <uidvalidity> <uid>]` (RFC 4315) unless the caller lacks
  `r` on the target. A flag no client may set (`\Recent`, an unknown
  `\` token), a keyword that is not an atom, or an invalid date-time is
  `BAD` (STORE applies the same flag rule). The request log entry's
  `detail.args` is `"<mailbox>" <n> octets`, never the message (empty
  when the command does not parse). `APPENDLIMIT=26214400` advertises
  a global 25 MiB message limit. A larger synchronizing message literal
  receives a tagged `NO [TOOBIG]` in place of the continuation. For an
  accepted message literal, all non-NUL octets are preserved in storage
  and in `BODY[]` and section reads. Command syntax and text literals
  such as a literal mailbox name retain their UTF-8 validation and
  separate command-size budget.
- `UID MOVE` into a mailbox the message already belongs to keeps the
  UID it holds there (and `COPYUID` names it) rather than minting a
  second slot, so an email is never two messages of one mailbox.
- `UID MOVE` answers in this order: an untagged
  `* OK [COPYUID <target uidvalidity> <src uids> <dst uids>] Moved`,
  then the expunge report (`* VANISHED <uids>` once QRESYNC is
  enabled, else `* N EXPUNGE` highest-sequence-first), then a tagged
  `OK [HIGHESTMODSEQ <n>] UID MOVE completed` naming the source
  account's updated mod-sequence. RFC 9051 section 6.4.8 requires
  COPYUID untagged and before the expunges (RFC 6851 section 4.3
  advises it), so a client learns the destination UIDs before hearing
  the sources are gone; RFC 6851 section 4.4 requires the
  HIGHESTMODSEQ. The client's MOVE handling reads the untagged COPYUID and
  keeps a tagged HIGHESTMODSEQ alongside it. A MOVE that moved nothing
  sends neither code, only `OK UID MOVE completed`. COPY keeps COPYUID
  on its tagged OK.
- Neither COPY nor MOVE sends `COPYUID` when the viewer lacks `r` on
  the target (RFC 4315 section 3; RFC 9051 section 6.4.7 makes it a
  MUST NOT): a client that could not SELECT the target is not told
  its UIDs.
- In a UID command's sequence set, `*` is the UID of the selected
  mailbox's last message (UIDNEXT when it is empty), RFC 3501
  section 9. It may stand alone (`UID FETCH *`), on either side of a
  range, or on both (`*:*`), and a range's ends may be written either
  way round (`4:2` is `2:4`). `*` is substituted before the range is
  ordered, so `99:*` against a last UID of 3 is `3:99` and names
  message 3, not nothing. The command resolves `*` once, so `UID FETCH
  ... (VANISHED)` filters retired UIDs and live messages with the same
  set. The QRESYNC `known-uids` SELECT parameter refuses `*` (`BAD`),
  as RFC 7162 section 7 forbids it there.
- `UID EXPUNGE <set>` removes every matched email that carries
  `\Deleted` *from the current mailbox*. If the email no longer
  belongs to any mailbox after the operation, the email is
  destroyed entirely (`email_destroyed`); otherwise it survives
  and contributes `email_updated`. EXPUNGE responses fire in
  descending sequence-number order so no per-line renumbering is
  required.
- `DELETE <mailbox>` removes the mailbox WITH its messages, the way a
  real server does, without relying on the client to empty it first:
  each member loses the membership, and one left in no mailbox is
  destroyed (the `UID EXPUNGE` rule). Any `[[acl]]` grant on it is
  revoked (`acl_revoked`). `DELETE INBOX` is refused, and so is a
  mailbox with inferiors (RFC 3501 would let a selectable parent turn
  `\Noselect`; the fixture has no `\Noselect` mailbox to model that).
  Shared with the Graph and Gmail deletes through
  `Fixture::destroy_mailbox_cascade`.

## Out of scope

- Plain (non-`UID`) `MOVE`; the client moves with `UID MOVE`.
- NOTIFY, COMPRESS.
- SETACL / DELETEACL / LISTRIGHTS - the ACL surface is read-only
  (`GETACL` / `MYRIGHTS` only; grants are fixture-authored or
  change-script-driven and cannot be changed over the wire). Whether a
  shared folder accepts writes is a different question, and is driven
  by the granted rights - see "Shared folders" below.
- XLIST - client falls back to LIST + attributes.

## Shared folders (NAMESPACE / ACL, RFC 2342 + 4314)

Drives ratatoskr's shared-folder sync (A5c). A fixture `[[acl]]`
grant shares an owned mailbox with another declared account:

```toml
[[acl]]
mailbox_id = "mbx-bob-inbox"   # owned by some account
identifier = "account-alice"   # the account it is shared with
rights = "lr"                  # RFC 4314 rights; default "lr"
```

- `NAMESPACE` -> `* NAMESPACE (("" "/")) (("#user/" "/")) NIL` on a
  fixture with any shared surface (static `[[acl]]`, scripted
  `acl_grant`, or a non-personal account);
  `* NAMESPACE (("" "/")) NIL NIL` otherwise.
- `LIST "" "#user/*"` -> the grantee sees each shared mailbox as
  `#user/<owner-name>/<owner-path>` (e.g. `#user/bob@example.com/
  INBOX`) with the owner's role attributes. A bare `LIST "" "*"`
  stays personal-only. Listing needs the lookup right `l`: a grant
  without it is left out of the listing (not an error) but still
  resolves by name for `SELECT` / `STATUS`, which need `r` instead.
  The owner segment uses the same slash and tilde escapes as
  mailbox components. The loader rejects two account names
  differing only in ASCII case.
- `MYRIGHTS <mailbox>` -> the authenticated account's rights: full
  `lrswipkxtea` on a personal mailbox it owns, the granted rights on
  a shared one. `NO` when the name doesn't resolve or the account
  holds no grant.
- `GETACL <mailbox>` -> `* ACL <mailbox> <owner> lrswipkxtea
  <grantee> <rights> ...` (owner first, always full rights, then each
  grant in declared order). Reading an ACL needs the administer right
  `a` (RFC 4314 section 4): an owner always holds it, a grantee only
  when its grant carries it. A grantee with `l` but not `a` gets
  `NO [NOPERM] GETACL requires the administer right ...`; one without
  `l` gets the same bare `NO GETACL unknown or inaccessible mailbox`
  as an unknown name, since RFC 4314 section 6 forbids GETACL
  revealing a mailbox LIST would not. Rights are read live.
- `SELECT #user/<owner>/<path>` + `UID FETCH` / `UID SEARCH` /
  `IDLE` read the owner's messages while the connection stays
  authenticated as the borrowing account (per-selection account
  override). A `#user/` path naming a real mailbox the account holds
  no grant on (typically one whose grant was revoked after discovery)
  returns `NO [NOPERM] SELECT access revoked`.
  A path naming no mailbox at all is `NO SELECT unknown
  mailbox`. `STATUS` and `EXAMINE` answer the same way.
- Writes are gated on the granted rights, not blanket-refused
  (personal selections hold `lrswipkxtea` and so pass). Rights are read
  live (the view `MYRIGHTS` reports), so a mid-session `acl_revoke` or
  `acl_grant` moves the gate without a reselect. `UID EXPUNGE` needs `e`; a selection
  lacking it gets `NO [NOPERM] UID EXPUNGE not permitted on the
  selected folder (requires "e", holds "lr")`. `UID STORE` is judged
  per flag (RFC 4314 section 4): changing `\Seen` needs `s`,
  `\Deleted` needs `t`, any other flag or keyword needs `w`. A STORE
  applies the changes the rights cover and silently leaves the rest
  (a `FLAGS` replace keeps flags it may not remove), and is refused
  whole - `NO [NOPERM] UID STORE ... (requires one of "w", holds
  "lrs")` - only when it could change nothing: `+FLAGS` / `-FLAGS`
  naming no flag whose right is held, or `FLAGS` with none of `s` /
  `t` / `w`. A grant of `lrswipkxte` therefore accepts the same
  writes a personal mailbox does. System flag names are matched
  case-insensitively; any other backslash token (`\Recent`, an
  unknown extension) is `BAD`, never stored as a keyword.
  `fixtures/imap-rights.toml` stages a `lrs` (seen-only), an `lte`
  (no read) and an `r` (no lookup) grant.
- `UID COPY` / `UID MOVE` resolve the target in both namespaces, so
  `#user/<owner>/<path>` names a target as well as a personal path
  does, and check rights on BOTH sides, in this order:
  1. Unknown target -> `NO [TRYCREATE]`; a `#user/...` path naming a
     real mailbox the account holds no grant on -> `NO [NOPERM] <cmd>
     target ... access revoked` (the SELECT distinction).
  2. Source: `UID MOVE` goes through the selection write gate above:
     refused `READ-ONLY` on an `EXAMINE` selection, and needing `t` +
     `e` (RFC 6851 4.2, the union of the STORE `\Deleted`, COPY and
     EXPUNGE rights) -> else `NO [NOPERM] UID MOVE not permitted on
     the selected folder ...`. `UID COPY` needs nothing beyond the
     selection, so a read-only (`lr` or `EXAMINE`) source copies.
  3. Target: `i` (RFC 4314 4 puts COPY's insert right on the
     destination) -> else `NO [NOPERM] <cmd> not permitted on the
     target folder ...`.
  Then the owner decides the shape. Same owner (`#user/bob/INBOX` ->
  `#user/bob/Archive`) is a plain in-account membership add. A target
  owned by a different account than the selection's owner (a shared
  selection into the borrower's own mailbox - the client's bulk move out
  of a shared folder - or a personal selection into someone's shared
  folder) gets a NEW message minted in the target's account (see
  "Mutation surface"), since a fixture `Email` belongs to exactly one
  account; it carries only the flags the caller may set there. A
  cross-owner MOVE then removes the source from the selected mailbox
  as an expunge would, destroying it when that was its last
  membership.
  `UID MOVE` into the selected mailbox itself is an accepted no-op
  that needs only `i` on it (RFC 6851 3.3: allowed whenever COPY there
  is), except on an `EXAMINE` selection.
  `fixtures/imap-shared-copy.toml` stages each rights split.
- `SELECT` on a shared folder with no write-shaped right (none of
  `i` / `w` / `s` / `e` / `t`) completes `OK [READ-ONLY]`, so a client
  learns the folder is read-only without a separate `MYRIGHTS` round
  trip. The tagged verb still names the command that was issued
  (`SELECT`, not `EXAMINE`). An insert-only (`lri`) grant is
  `READ-WRITE` with `PERMANENTFLAGS ()`.
- `fixtures/shared-rights.toml` stages a read-only (`lr`) and a
  writable (`lrswipkxte`) shared folder in the same fixture, which is
  what a consumer needs in order to prove it distinguishes them
  rather than assuming one.

### Mid-session grant / revoke

Grants are not load-time-only. The change script's `acl_grant` /
`acl_revoke` ops (see `docs/fixture-format.md` "Incremental change
scripts") mutate the grant set through the same
`POST /test/fixture/step` path every other op uses, and every
shared-folder read path re-resolves grants from the live fixture on
each command. So on one connection, with no reconnect:

- an `acl_grant` makes a previously invisible mailbox appear in
  `LIST "" "#user/*"`, become selectable, and start reporting rights
  through `MYRIGHTS` / `GETACL`;
- an `acl_revoke` makes a previously visible one disappear from the
  listing and answer `NO [NOPERM] SELECT access revoked`.

A change to the rights on the CURRENTLY selected mailbox is announced
to that session before its next command (and on IDLE entry and each
IDLE wake), untagged and only when something moved:
`* OK [PERMANENTFLAGS (...)] permanent flags changed`, then
`* OK [READ-WRITE]` / `* OK [READ-ONLY] access changed` (RFC 4314
section 4). The write gate is the authority; the announcement is what
lets the client stop offering what it would refuse. Read access is
latched for the open selection (RFC 4314 does not require `r` to be
rechecked after SELECT): after a full revoke the session is told
`PERMANENTFLAGS ()` + `READ-ONLY`, every write refuses, and `UID
FETCH` / `UID SEARCH` / `IDLE` keep serving until it reselects.

Both advance the grantee's state token as well as the owner's, so a
consumer polling as the grantee sees the change on its next sync the
same way an email or mailbox change would surface.
`fixtures/imap-acl-lifecycle.toml` stages both cases (grant first,
then revoke) against a live connection; `tests/acl_lifecycle.rs`
drives it.

## Guarantees the client depends on

- The greeting is sent on connect.
- Every FETCH response carries `UID`, listed or not.
- Every SELECT / EXAMINE reports `UIDVALIDITY`.
- `CHANGEDSINCE` is accepted because CONDSTORE is advertised.
- `ENABLE QRESYNC` is answered with `* ENABLED QRESYNC`.

## Fixture controls

In `[imap]`, `capabilities` and `authenticated_capabilities` can
independently replace the ordered CAPABILITY tokens before and after
authentication. The authenticated list also appears in the tagged
LOGIN and AUTHENTICATE completion. A configured advertisement is
literal, including STARTTLS if present. Command support still follows
the mock implementation. Each list can enable either `LITERAL+` or
`LITERAL-`; the loader rejects a list containing both. The default
capability list enables neither extension.

For LIST, `list_children = true` adds `\HasChildren` or
`\HasNoChildren` based on visible mailbox paths.
`list_special_use = true` accepts `RETURN (SPECIAL-USE)`, which
returns the same matching mailboxes and omits the child flags.
`list_suppress_flags` removes the specified role flags
case-insensitively. `list_unmarked_subtrees` adds `\UnMarked` to
each listed mailbox path and its descendants, with case-sensitive
path matching. These settings apply to real mailbox entries.
Synthesized hierarchy parents keep their normal `\Noselect` reply.

`fixtures/altibox.toml` supplies both observed capability lists and
configures LIST to suppress the Inbox and Archive flags and mark the
Archives subtree as `\UnMarked`. For implicit TLS use
`--imaps-port 993` or `--imaps-port 0` for an ephemeral port, with
`--tls-san imap.altibox.no` if the client verifies that hostname.
