# IMAP

Use `fixtures/imap-small.toml` for a first sync. Connect to the `IMAP`
port in the [readiness file](../orchestration.md#readiness-sentinel-contract)
on `127.0.0.1`. Send each command with a tag and a CRLF line ending.
These commands leave the fixture unchanged.

```text
a LOGIN test@example.com test
b LIST "" "*"
c EXAMINE INBOX
d UID SEARCH UNSEEN
e UID FETCH 1:* (UID FLAGS)
f LOGOUT
```

Expect `INBOX` and `Archive`, two messages in INBOX and one unread
message. With the default settings, commands `d` and `e` return

```text
* SEARCH 2
d OK UID SEARCH completed
* 1 FETCH (UID 1 FLAGS (\Seen))
* 2 FETCH (UID 2 FLAGS (\Flagged))
e OK UID FETCH completed
```

| To test | Start with |
|---|---|
| Login errors, TLS or capability negotiation | [Connection lifecycle](#connection-lifecycle) and [fixture controls](#fixture-controls) |
| Folder discovery and counts | [Folder listing](#folder-listing) and [opening a mailbox](#opening-a-mailbox) |
| Message filters and attachment downloads | [UID SEARCH](#uid-search) and [UID FETCH](#uid-fetch) |
| Writeback and removal | [Changing messages](#changing-messages) and [CLOSE](#close-and-uid-expunge) |
| Shared access and revocation | [Shared folders](#shared-folders) |
| Polling, push and reconnects | [Selected mailbox updates](#selected-mailbox-updates), [resync](#condstore-and-qresync) and [UID resets](#uid-space-reset) |
| Handling broken server replies and permissive parsing | [IMAP quirks](#imap-quirks) |

## Connection lifecycle

The greeting is `* OK saehrimnir IMAP4rev1 ready`. Choose the port
according to how your client starts TLS.

- **Plain or STARTTLS** uses `IMAP`. To upgrade, issue `STARTTLS` before
  authenticating, wait for the tagged `OK Begin TLS negotiation now`,
  then start TLS and issue `CAPABILITY` again. You still need to log in.
  Already encrypted or authenticated connections get `BAD` on STARTTLS.
  Bytes buffered after the STARTTLS command cause `* BYE` and disconnect.
- **Implicit TLS** uses `IMAPS`. Pass `--imaps-port 0` for an assigned
  port or give a fixed port. The TLS handshake precedes the greeting.

Both use the same self-signed certificate. Trust this run's
`tls-cert.pem` in the client. Use `--tls-san NAME` for additional
hostnames. A handshake interrupted by shutdown or exceeding ten seconds
ends the connection. See [Transport](../orchestration.md#transport).

### Capabilities and command support

The default capability list, in order, is

```text
IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL APPENDLIMIT=26214400
```

Before authentication on a plain connection, `CAPABILITY` appends
`STARTTLS`. Successful login includes the authenticated list in the
tagged `OK [CAPABILITY ...]`. [Fixture overrides](#fixture-controls)
can change both lists.

The mock implements a subset of IMAP4rev1. Use the UID forms of
`SEARCH`, `FETCH`, `STORE`, `COPY`, `MOVE` and `EXPUNGE`. The plain
verbs get tagged `BAD`. Other unsupported commands include `UNSELECT`,
`CHECK`, `SUBSCRIBE`, `UNSUBSCRIBE`, `LSUB`, `XLIST`, `ID`, `NOTIFY`,
`COMPRESS`, `SORT` and `THREAD`. Advertising a command in a fixture
does not implement it. MULTIAPPEND and BINARY are unsupported too.

### Authentication

Use `LOGIN` or `AUTHENTICATE` before listing or opening folders.
Credentials work over either transport. The mock accepts arbitrary
passwords and bearer tokens even with HTTP OAuth enforcement enabled.
To test a rejected password, send exactly `saehrimnir-reject-auth`
with `LOGIN`, `AUTHENTICATE PLAIN` or `AUTHENTICATE LOGIN`. The result
is `NO [AUTHENTICATIONFAILED]` and you can retry on the same connection.

The username matches the `name` of a fixture `[[account]]`,
ignoring surrounding whitespace and ASCII case. An unknown identity
succeeds on the primary account. Check the listing if a login succeeds
but shows unexpected mail.

| Command | How to supply the identity |
|---|---|
| `LOGIN user password` | Send exactly two space-separated arguments. Use atoms, quoted strings or [literals](#literals). Quote passwords containing spaces, `*` or `%`. An empty password can be written as `""`. |
| `AUTHENTICATE PLAIN` | Send one base64 token encoding `authzid\0user\0password` in UTF-8 with two NUL separators. Only `authzid` may be empty. The middle field selects the account. |
| `AUTHENTICATE LOGIN` | Answer `+ VXNlcm5hbWU6` and `+ UGFzc3dvcmQ6` with separate base64 username and password lines. An initial username skips the first prompt. Invalid base64 gets `BAD`. |
| `AUTHENTICATE XOAUTH2` or `OAUTHBEARER` | Base64 of the SASL data. An `auth=Bearer <token>` field for a declared account takes priority. Otherwise the mock tries `user=...` or `n,a=...,` in the `\x01`-separated fields. |

Send the initial SASL response on the command line or wait for a
continuation (`+` for PLAIN and the bearer mechanisms). A `*` response
to a prompt cancels with tagged `BAD`. An unsupported mechanism gets
`NO`. Account selection happens once. Invalidating a token leaves an
open session bound to its account. See [OAuth](oauth.md).

Malformed `LOGIN` arguments, invalid PLAIN base64 and malformed PLAIN
fields get tagged `BAD`. You can retry on the same connection. For
example, `LOGIN alice` gets `BAD`, while `LOGIN alice ""` succeeds.
Malformed bearer data can still select the primary account.

## Folder listing

`LIST "" "*"` returns personal mailboxes, including unsubscribed ones.
For other accounts' grants, issue `LIST "" "#user/*"` separately.
`NAMESPACE` reports one of these two layouts.

```text
* NAMESPACE (("" "/")) NIL NIL
* NAMESPACE (("" "/")) (("#user/" "/")) NIL
```

The second applies when there is an ACL grant, a scripted `acl_grant`
or a non-personal account. It can appear even when the logged-in
account sees no [shared folders](#shared-folders).

- `LIST "" ""` returns the delimiter and the personal root as
  `* LIST (\Noselect) "/" ""`. An empty pattern with a `#user/`
  reference reports that root if advertised.
- `*` matches across levels. `%` stays within one level. A trailing
  `%` also exposes matching parents inferred from visible descendants
  as `\Noselect` when the parent itself is absent or hidden.
- A reference such as `LIST "Work" "%"` names a literal level. A
  trailing slash on the reference or leading slash on the relative
  pattern is optional. A pattern starting with `#user/` overrides the
  reference.
- Roles produce `\Inbox`, `\Archive`, `\Drafts`, `\Sent`, `\Trash`,
  `\Junk` or `\Important` in `* LIST (attributes) "/" "path"`, even
  without `SPECIAL-USE` in CAPABILITY. See [fixture controls](#fixture-controls)
  for suppressing flags and adding child attributes.

### Mailbox names

Use the returned path in later commands. The Inbox role anchors `INBOX`
and its descendants regardless of the fixture's display name. Other
paths join names with `/`. A literal slash within a component becomes
`~2F` and a tilde becomes `~7E`. At the root, a non-role name `INBOX`
or a literal `#user` gets a `~00` prefix. The owner component in
`#user/<owner>/<path>` also escapes slashes and tildes.

Encode the resulting path in canonical modified UTF-7, including the
LIST reference and pattern. For example, a single mailbox named
`R&D/2026` appears as `"R&-D~2F2026"`. Invalid encodings get `BAD`.
Path comparisons ignore ASCII case after decoding. LOGIN usernames
and GETACL identifiers use ordinary IMAP strings.

### Creating, renaming and deleting folders

`CREATE`, `RENAME` and `DELETE` operate in the logged-in account's
personal namespace. A shared grant cannot edit another account's tree.

- `CREATE Work/Plans` needs an existing `Work` parent. The new mailbox
  is subscribed and has no role. A trailing slash is ignored.
- `RENAME Work/Plans Archive/Plans` moves the folder and its descendants.
  The folder keeps its UIDs. The destination parent must exist and
  cannot be the source or its descendant. Both CREATE and RENAME refuse
  an occupied destination with `NO`.
- `RENAME INBOX Saved` creates `Saved` and moves the messages there in
  source UID order with new destination UIDs. INBOX keeps its children,
  UIDVALIDITY and UIDNEXT. Its old UIDs retire. Memberships in other
  folders survive.
- `DELETE Work/Plans` removes the folder, its grants and its message
  memberships, including unmarked mail. Messages with no other folder
  disappear entirely. Deleting INBOX or a folder with children gets `NO`.

## Opening a mailbox

`STATUS INBOX (MESSAGES UNSEEN RECENT UIDNEXT UIDVALIDITY HIGHESTMODSEQ)`
reads a folder without selecting it. Request at least one of those items
in a single parenthesized list. Names are case-insensitive and the reply
keeps request order. `UNSEEN` here is a count. An empty list, an unknown
item or extra arguments after the list get tagged `BAD` with no
`* STATUS` reply. A rejected list does not enable CONDSTORE.

`SELECT INBOX` opens the folder for writes subject to
[access rights](#shared-folders). `EXAMINE INBOX` always opens it
read-only. Both report the following before the tagged `OK [READ-WRITE]`
or `OK [READ-ONLY]`.

| Response | Meaning |
|---|---|
| `* n EXISTS` and `* 0 RECENT` | Total messages, including those marked `\Deleted`. The mock never assigns `\Recent`. |
| `* FLAGS (...)` and `* OK [PERMANENTFLAGS (...)]` | Supported system flags and the flags this session may change. `\*` allows custom keywords. EXAMINE gives `PERMANENTFLAGS ()`. |
| `* OK [UNSEEN n]` | Sequence number of the first unread message. Omitted if none are unread. |
| `* OK [UIDVALIDITY n]` and `* OK [UIDNEXT n]` | Mailbox identity for cached UIDs and the next UID to assign. |
| `* OK [HIGHESTMODSEQ n]` | Current modification sequence of the owner account, even without CONDSTORE. |

A replacement SELECT or EXAMINE sends `* OK [CLOSED] previous mailbox closed`
before opening the new folder. Even malformed or refused attempts leave
nothing selected. To leave a selection without expunging, select or
examine another folder, or use `LOGOUT`. [CLOSE](#close-and-uid-expunge)
can remove mail.

### UIDs and sequence numbers

Initial UIDs start at 1 in email declaration order within each mailbox.
Each addition gets the next UID. Removing a message leaves a gap.
UIDNEXT never falls within a mailbox incarnation. Sequence numbers
count live messages in ascending UID order starting at 1 and can shift
after removals.

Use a positive number, a comma-separated set or inclusive ranges,
for example `1,4:7,9:*`. Either endpoint can be `*`, the last live UID
(UIDNEXT in an empty folder). The server substitutes it before ordering
the endpoints. Thus `4:2` equals `2:4` and `99:*` still matches UID 3
if 3 is the last UID. A missing UID contributes no message.

## UID SEARCH

`UID SEARCH UNSEEN OR FROM "alice" SUBJECT "review"` finds unread
messages matching either string. Adjacent keys mean AND. Use `NOT`
with one key, `OR` with two, and parentheses to group keys. The reply
lists UIDs in ascending order, for example `* SEARCH 2 5`, or just
`* SEARCH` for no matches.

| Keys | What matches |
|---|---|
| `ALL`, `OLD` | All live messages. `NEW` and `RECENT` match nothing. |
| `SEEN`, `ANSWERED`, `DELETED`, `DRAFT`, `FLAGGED` | Messages carrying that flag. Prefix with `UN` to invert. |
| `KEYWORD atom`, `UNKEYWORD atom` | Presence or absence of a keyword, ignoring ASCII case. |
| `UID 4:7`, `4:7` | The first filters by UID. A bare set filters by sequence number even in UID SEARCH, and its `*` means the last sequence number. |
| `FROM`, `TO`, `CC`, `BCC`, `SUBJECT`, `HEADER field string` | A substring of the unfolded header value. `HEADER X-Test ""` checks for the field's presence. |
| `BODY string`, `TEXT string` | A substring of the body or of the entire message, respectively. |
| `LARGER n`, `SMALLER n` | Strict comparison with `RFC822.SIZE` in octets. |
| `BEFORE`, `ON`, `SINCE` | INTERNALDATE in UTC, compared with a date such as `15-Jan-2026`. SINCE includes that day. |
| `SENTBEFORE`, `SENTON`, `SENTSINCE` | The date in the message's Date header in its own offset. A missing or unparseable date never matches. |

Content searches use the message as served by `BODY[]`, including raw
fixtures. Matching ignores case and treats invalid UTF-8 lossily.
The server does no MIME transfer decoding or RFC 2047 decoding for
search. To find attachments, inspect `BODYSTRUCTURE` on candidate UIDs.

An optional leading `CHARSET US-ASCII` or `CHARSET UTF-8` is accepted.
Other charsets get `NO [BADCHARSET (US-ASCII UTF-8)]`. Unknown keys,
missing operands and empty criteria get `BAD`. There is no `MODSEQ`
search key, `RETURN` clause, ESEARCH or thread search.

## UID FETCH

`UID FETCH 1:* (UID FLAGS INTERNALDATE RFC822.SIZE ENVELOPE)` returns
one requested row per matching message. In `* 1 FETCH (UID 2 ...)`,
1 is the current sequence number. The server prepends UID if omitted
and otherwise keeps the requested order. Duplicate attributes collapse.
Extra [unsolicited rows](#selected-mailbox-updates) can precede the
requested rows.

- `INTERNALDATE` comes from `received_at`. `ENVELOPE` uses the email's
  structured fields, including `sent_at`. Sender and a missing Reply-To
  default to From. A raw header override can therefore differ from
  the envelope.
- `RFC822.SIZE` counts the octets returned by `BODY[]`. `BODYSTRUCTURE`
  describes the MIME parts. `MODSEQ` supplies the message's
  [modification sequence](#condstore-and-qresync).
- Unknown attributes reject the whole request with `BAD`. Use explicit
  items. The `ALL`, `FAST` and `FULL` macros and bare `BODY` are unsupported.

### Message bodies

Both `BODY[...]` and `BODY.PEEK[...]` return literals labelled
`BODY[...]`. **Neither sets `\Seen` in this mock.** Use UID STORE to
mark mail read. The `RFC822` aliases below return the same bytes under
their own names.

| Fetch item | Bytes |
|---|---|
| `BODY[]` or `RFC822` | Complete RFC 822 message |
| `BODY[HEADER]` or `RFC822.HEADER` | Header block including its terminating blank line, if present |
| `BODY[TEXT]` or `RFC822.TEXT` | Everything after that blank line |
| `BODY[HEADER.FIELDS (From Subject)]` | Only the named top-level fields and the terminating blank line |
| `BODY[HEADER.FIELDS.NOT (Received)]` | All other top-level fields and the terminating blank line |
| `BODY[1.2]` | Transfer-encoded leaf payload or framed body of a nested multipart |
| `BODY[1.2.MIME]` | That part's MIME header block including its blank line |

Header names can be atoms, quoted strings or literals. Matching ignores
case. The response uppercases the requested names and preserves field
order, repeated fields and folded lines in the literal.

Part paths start at 1. A single leaf has section `1`. With both
`body_text` and `body_html`, the message is `multipart/alternative`
with plain text first. With attachments, `multipart/mixed` wraps the
body as part 1, then each attachment in order. With both body formats
and one attachment, fetch `1.1` for plain text, `1.2` for HTML and `2`
for the attachment. Structured multipart boundaries depend only on
content. A missing part returns `NIL`.

For [parsed mail](../fixture-format.md#parsed-rfc-822-messages),
including APPEND, part reads preserve original boundaries and transfer
encodings. For the [opaque `body_raw_bytes` override](../fixture-format.md#cross-protocol-raw-bytes-escape-hatch),
BODYSTRUCTURE describes one text/plain leaf of the full raw size.
`BODY[1]` returns the text after the header block and `BODY[1.MIME]`
returns the raw header block. Other numbered paths return `NIL`.
Without a blank line, the entire raw block counts as headers.

Append `<offset.count>` to any supported BODY or BODY.PEEK section
to read part of it. For example, `BODY.PEEK[2]<512.256>` returns
`BODY[2]<512>` and up to 256 octets beginning at zero-based offset 512
of part 2. Both numbers are unsigned 32-bit decimals. Count must start
with a nonzero digit. At or past EOF the literal has length zero.
A missing part still yields `NIL` with the requested origin.
Malformed ranges and ranges on RFC822 aliases get `BAD`.

## Changing messages

Writes affect the running fixture across connections and protocols.
For tests that expect a clean baseline, see [reset between runs](../orchestration.md#reset-between-runs).

### UID STORE

`UID STORE 1:3 +FLAGS (\Seen review)` adds flags. Use `-FLAGS` to
remove them or `FLAGS` to replace the writable set. `FLAGS ()` clears
it. Use the following keywords in your fixture.

| IMAP flag | Fixture keyword | Required right |
|---|---|---|
| `\Seen` | `$seen` | `s` |
| `\Deleted` | `$deleted` | `t` |
| `\Flagged` | `$flagged` | `w` |
| `\Draft` | `$draft` | `w` |
| `\Answered` | `$answered` | `w` |
| Custom atom, e.g. `review` | Same spelling | `w` |

IMAP recognizes the five system keywords in fixtures regardless of
ASCII case. STORE and APPEND accept both columns as flag names.
Unknown backslash flags including `\Recent` and invalid keyword atoms
get `BAD`. STORE compares custom keywords by exact spelling, while
SEARCH ignores ASCII case.

STORE reports each applied message with `* n FETCH (UID u FLAGS (...))`.
Append `.SILENT` to the operation to suppress these flags. With
CONDSTORE enabled, STORE reports `MODSEQ` even with `.SILENT`.

For a conditional write, use
`UID STORE 1:3 (UNCHANGEDSINCE 5) +FLAGS (\Seen)`. Messages with
MODSEQ above 5 stay untouched. The tagged `OK [MODIFIED <uids>]`
identifies skipped UIDs. Other matches still receive the change.

### CLOSE and UID EXPUNGE

Marking a message `\Deleted` leaves it searchable and fetchable over
IMAP. It already hides the email from JMAP. Choose the removal command
according to whether you want to keep the selection open.

| Command | Effect |
|---|---|
| `UID EXPUNGE 2:5` | Removes marked messages in that UID set and keeps the mailbox open. Requires `e`. |
| `CLOSE` | Removes **all** marked messages in the selected mailbox, including marks from other sessions, then returns to authenticated state. With EXAMINE or without the current `e` right it succeeds without removing anything. |
| Replacement `SELECT`, `EXAMINE` or `LOGOUT` | Ends the selection without expunging. |

Removal retires the UID in this mailbox. The email disappears entirely
only when it loses its last membership. A surviving membership keeps
its UID and the shared `\Deleted` flag.

UID EXPUNGE reports removals as `* n EXPUNGE` in descending sequence
order. After `ENABLE QRESYNC` it sends `* VANISHED <uids>` instead,
with `[HIGHESTMODSEQ n]` on the tagged OK if anything was removed.

CLOSE sends no EXPUNGE, VANISHED or updated HIGHESTMODSEQ to the closing
session ([RFC 3501 section 6.4.2](https://www.rfc-editor.org/rfc/rfc3501#section-6.4.2),
[RFC 7162 section 3.2.8](https://www.rfc-editor.org/rfc/rfc7162#section-3.2.8)).
Other sessions see the removals on their next update. CLOSE
with arguments or without a selection gets `BAD`. For example, after
LOGIN and SELECT INBOX on a fresh `imap-small.toml` connection,
without CONDSTORE, the exchange is

```text
C: c UID STORE 1 +FLAGS.SILENT (\Deleted)
S: c OK UID STORE completed
C: d CLOSE
S: d OK CLOSE completed
C: e STATUS INBOX (MESSAGES UIDNEXT HIGHESTMODSEQ)
S: * STATUS "INBOX" (MESSAGES 1 UIDNEXT 3 HIGHESTMODSEQ 3)
S: e OK STATUS completed
```

### UID COPY and UID MOVE

`UID COPY 1:3 Archive` leaves the source in place.
`UID MOVE 1:3 Archive` removes it from the source without requiring a
prior STORE. The destination can be personal or shared.

- **Same owner.** COPY adds a mailbox membership to the same email.
  Flags are shared across memberships. A repeat copy to a folder
  already holding the message assigns no UID. MOVE to such a folder
  keeps and reports the existing destination UID. Moving into the
  selected folder itself is a no-op.
- **Different owners.** The target receives an independent message
  with a new id, the same content and INTERNALDATE, new attachment
  blob ids, threading in the destination account and only the flags
  the caller can set there. MOVE then removes the source membership.

`[COPYUID <destination UIDVALIDITY> <source UIDs> <destination UIDs>]`
pairs UIDs positionally in ascending source order. COPY includes it on
the tagged OK for newly assigned UIDs. MOVE sends it in an untagged OK
before reporting source removals as EXPUNGE or VANISHED. Both omit
COPYUID if the caller lacks `r` on the target or there are no pairs.
A MOVE that moved mail includes the source's updated HIGHESTMODSEQ
on its tagged OK even without QRESYNC.

### APPEND

`APPEND <mailbox> [(<flags>)] ["<date-time>"] <literal>` files one
message in the named folder. You can append after login, including
while examining a mailbox. Use a quoted date such as
`"15-Jan-2026 12:00:00 +0100"` to set INTERNALDATE. Otherwise it
defaults to the latest received timestamp across the fixture, or
`2026-01-01T00:00:00Z` if there is no mail.

The owning account gets a new email with only the flags the caller
can set there. The tagged OK includes `[APPENDUID <UIDVALIDITY> <UID>]`
when the caller has `r` on the target. Appending to the open mailbox
announces the new EXISTS total before that OK.

The message [literal](#literals) can carry non-UTF-8 bytes. The server
preserves them in `BODY[]`. NUL, extra data after the message or an
invalid date-time gets `BAD`. The limit is 26,214,400 octets (25 MiB).
A larger synchronizing message gets `NO [TOOBIG]` instead of a continuation.

## Shared folders

Grant access by fixture id, then address the folder over IMAP by
account name and mailbox path. For example, in
`fixtures/imap-shared-copy.toml` this grant lets Alice read Bob's INBOX.

```toml
[[acl]]
mailbox_id = "mbx-bob-inbox"
identifier = "account-alice"
rights = "lr"
```

Log in as `alice@example.com` and try

```text
b LIST "" "#user/*"
c MYRIGHTS "#user/bob@example.com/INBOX"
d SELECT "#user/bob@example.com/INBOX"
e UID COPY 1 INBOX
```

The source is Bob's read-only folder. The destination is Alice's
personal INBOX. While Bob's mailbox is open, SEARCH, FETCH, IDLE,
UIDs, counts and modification sequences all refer to Bob's mail.

### Rights by operation

`MYRIGHTS` reports the current grant or `NO` for an unknown or
inaccessible name. The owner holds `lrswipkxtea`. A grant defaults to
`lr`. See [fixture ACLs](../fixture-format.md#shared-folder-acls-optional).

| Operation | Rights checked |
|---|---|
| LIST | `l` for lookup. A grant without it stays hidden but may be usable by name. |
| SELECT, EXAMINE, STATUS | `r` to read |
| GETACL | `l` and `a`. Without lookup, the result is the same `NO` as for an unknown folder. Without administer but with lookup, it is `NO [NOPERM]`. |
| UID STORE | `s` for Seen, `t` for Deleted, `w` for other flags and keywords |
| UID EXPUNGE, removal by CLOSE | `e` to expunge. Without it, UID EXPUNGE gets `NO [NOPERM]` and CLOSE succeeds without removal ([RFC 4314 section 4](https://www.rfc-editor.org/rfc/rfc4314#section-4)). |
| APPEND, UID COPY | `i` on the target. COPY works from a read-only source. |
| UID MOVE | `t` and `e` on the source, `i` on the target. A move into the source itself needs only `i`. |

GETACL lists the owner's account name and full rights first, then
grantee names and rights in grant order. `SETACL`, `DELETEACL` and
`LISTRIGHTS` are unsupported. The mock accepts `p`, `k` and `x` in
grants but offers no shared-folder posting or tree-editing commands
that use them.

SELECT reports `READ-WRITE` when the viewer has any of `i`, `w`, `s`,
`e` or `t`. An insert-only `lri` grant therefore gives `READ-WRITE`
with `PERMANENTFLAGS ()`. EXAMINE refuses UID STORE, UID EXPUNGE and
UID MOVE (including a move into the same mailbox) with `NO [READ-ONLY]`.

With partial rights, STORE applies the permitted changes. A replacement
retains flags the caller cannot remove. A nonempty `+FLAGS` or `-FLAGS`
request with no permitted flags gets `NO [NOPERM]`. Replacement gets
that refusal if the caller holds none of `s`, `t` and `w`. In
`fixtures/imap-rights.toml`, try replacing the flags of Bob's Projects
message as Alice. The `lrs` grant lets her change `\Seen` and keeps
the existing `\Flagged`.

SELECT, EXAMINE and STATUS return `NO` for an unknown mailbox and
`NO [NOPERM]` for a real shared path without a grant or without `r`.
APPEND, COPY and MOVE give `NO [TRYCREATE]` for an unknown target and
`NO [NOPERM]` for a shared target without a grant. For COPY and MOVE
the server resolves the target, checks the source, then checks insert
access on the target.

### Changing access mid-session

Use `fixtures/imap-acl-lifecycle.toml`. Log in as Alice, then
[advance the script](../orchestration.md#advance-a-script) with
`POST /test/fixture/step` on the JMAP port. The `grant-projects` step
adds Bob's Projects folder to Alice's listing. The `revoke-inbox` step
removes his INBOX. Both accounts' state advances on a grant or revoke.

The server checks write rights live. On an open selection it reports
changes to `PERMANENTFLAGS` and then to `READ-WRITE` or `READ-ONLY`
before the next command or during IDLE. Only changed values appear.
Read access lasts for the open selection, so FETCH, SEARCH and IDLE
continue after revocation. Selecting the folder again gives
`NO [NOPERM] SELECT access revoked`.

## Selected mailbox updates

After SELECT or EXAMINE, poll with `NOOP` or issue `IDLE` and wait for
`+ idling`. Send an untagged `DONE` line to finish. The server checks
for updates after the continuation, on wakes from changes to the
owner's account and again at DONE, then replies `OK IDLE terminated`
with the original tag. IDLE without a selection gets `BAD`.

Several changes can combine into one report. The server sends them
in this order.

1. Removals of previously announced messages give `* n EXPUNGE` in
   descending sequence order, or `* VANISHED <uids>` with QRESYNC.
   An arrival that disappeared between checks produces neither.
2. Arrivals give `* n EXISTS` with the new total, even if simultaneous
   removals kept that total unchanged. Any reported membership change
   also gives `* 0 RECENT`.
3. Surviving messages whose MODSEQ advanced give `* n FETCH (UID u FLAGS (...))`
   with the resulting sequence numbers and, with CONDSTORE, MODSEQ.
   Fetch arrivals separately for their flags.

For example, if UID 1 leaves a two-message mailbox and another client
flags UID 2, a polling connection can see

```text
C: a NOOP
S: * 1 EXPUNGE
S: * 0 RECENT
S: * 1 FETCH (UID 2 FLAGS (\Flagged))
S: a OK NOOP completed
C: b NOOP
S: b OK NOOP completed
```

Other commands that keep a selection open can report changes too.
The server waits for a complete command, including literals. UID
commands use the same numbering for pending updates and their own
results. Updates precede the command's numbered responses, even for
`.SILENT` STORE. An unsolicited FETCH can be outside the requested
UID set or duplicate a requested UID with different attributes. The
next poll skips the session's own STORE, COPY, MOVE and EXPUNGE effects.

A UID SEARCH with a bare sequence set anywhere in its criteria defers
removals until the next command that permits them. Removed messages
keep their announced positions but cannot match. Arrivals and flag
updates use that same numbering. A `UID <set>` criterion alone allows
immediate removal reports.

## CONDSTORE and QRESYNC

HIGHESTMODSEQ starts at 1 and advances with the owning account's state.
An unrelated change elsewhere in that account can produce an empty
recheck. A message's MODSEQ starts at 1 for baseline mail and reflects
its last creation or update. The same email in multiple mailboxes
shares a MODSEQ, so a change in one folder can cause flag reports in
another.

### Fetching changes

`UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 5)` returns live matches
with MODSEQ strictly above 5. Use parentheses around the attributes
when supplying modifiers. CHANGEDSINCE adds MODSEQ to requested rows
automatically. Without it, request MODSEQ explicitly to receive it in
solicited FETCH rows.

Any of the following enables CONDSTORE for the rest of the connection.

- `ENABLE CONDSTORE` or `ENABLE QRESYNC`
- SELECT or EXAMINE with `(CONDSTORE)` or a QRESYNC parameter
- UID FETCH with MODSEQ or CHANGEDSINCE
- UID STORE with UNCHANGEDSINCE
- STATUS requesting HIGHESTMODSEQ

`ENABLE` lists recognized extensions in `* ENABLED` and ignores unknown
ones. Enabling QRESYNC changes live removal reports to VANISHED for
the rest of the connection.

### Resuming a cached mailbox

After login, enable QRESYNC before using either the selection parameter
or the FETCH modifier VANISHED. Otherwise the command gets `BAD`.
For a client that cached UIDVALIDITY 1, HIGHESTMODSEQ 5 and UIDs 1 to 9,
try

```text
b ENABLE QRESYNC
c SELECT INBOX (QRESYNC (1 5 1:9))
d UID SEARCH ALL
```

With a matching UIDVALIDITY, the server sends `* VANISHED (EARLIER)`
for retired UIDs, then FETCH rows with UID, FLAGS and MODSEQ for
live messages changed since 5. The optional known-UID set restricts
**both** reports. Use UID SEARCH ALL to discover new UIDs outside
that set. A different UIDVALIDITY suppresses both reports. Rebuild
the cache for the new mailbox.

The same parameter works with EXAMINE. UIDVALIDITY and MODSEQ must be
nonzero, with MODSEQ at most 2^63-1. A known-UID set cannot contain
`*`. Optional sequence match data `(<known-seqs> <known-uids>)`
requires ascending, disjoint numbers or ranges, no stars and equal
member counts. The server validates these sets but uses its own UID
history for removals. Malformed or unknown select parameters get `BAD`.

To request history on an open mailbox, use
`UID FETCH 1:9 (FLAGS) (CHANGEDSINCE 5 VANISHED)`. In both forms,
`VANISHED (EARLIER)` can include every retired UID in the set,
even those removed before the supplied MODSEQ. It precedes FETCH
rows and never decrements the session's message count. A live
`VANISHED` can also name the same UID. Only the live report decrements
the count.

### Mailbox incarnations

UIDVALIDITY defaults to 1. Deleting a mailbox and creating another at
the same path gives a higher value. This also applies to paths vacated
by renaming or moving a parent, including its children's paths.
A mailbox arriving at an old path must exceed that path's previous
UIDVALIDITY even if it keeps its own UIDs.

Reusing a destroyed mailbox id in a script also raises UIDVALIDITY.
UIDs restart at 1 if the destruction and recreation happen in separate
steps. Within a single step they continue past the old assignments.

### UID-space reset

Use `mailbox_reset_uids` in a [change script](../fixture-format.md#incremental-change-scripts)
to simulate an index rebuild. It raises UIDVALIDITY and numbers live
messages from 1 in order, leaving their MODSEQs alone. The owner's
state advances. Try the first two steps in `fixtures/imap-uid-reset.toml`
or its Lua equivalent.

| INBOX | Live UIDs | UIDNEXT | UIDVALIDITY |
|---|---|---|---|
| Fresh fixture | 1, 2, 3 | 4 | 1 |
| `expunge-middle` | 1, 3 | 4 | 1 |
| `rebuild-inbox` | 1, 2 | 3 | 2 |

### Stale sessions and rewinds

If a selected mailbox disappears or its UIDVALIDITY changes, the server
sends `* BYE selected mailbox changed incarnation` and disconnects on
the next command or IDLE wake. `POST /test/fixture/reset` also ends
selected sessions this way even if UIDVALIDITY stays the same.
Connections with nothing selected stay open.

By default a [fixture reset](../orchestration.md#reset-between-runs)
restores the original UIDs and UIDVALIDITYs. Stop syncing and clear
the client's cache before resetting, or start the server with
`--uidvalidity-epoch N`. That option adds an offset to reported
UIDVALIDITYs and raises the offset on reset so reconnecting clients
can detect the rewind. Even an explicit `0` enables this behavior.
If the new values would exceed 32 bits, reset returns HTTP 409 and
leaves the running state intact.

## Fixture controls

Use `[imap]` in TOML or `imap({...})` in Lua. For example, to test
clients that switch literal handling after login and inspect child
attributes, add this table to a fixture.

```toml
[imap]
capabilities = ["IMAP4REV1", "STARTTLS", "AUTH=PLAIN"]
authenticated_capabilities = ["IMAP4REV1", "LITERAL-", "CHILDREN"]
list_children = true
list_suppress_flags = ['\Archive']
list_unmarked_subtrees = ["Archive"]
```

The two capability lists independently replace the ordered defaults.
The pre-auth list applies even after STARTTLS and on implicit TLS.
The authenticated list also appears in the LOGIN or AUTHENTICATE
completion. Tokens and suppressed flags must be nonempty printable
ASCII without spaces. The server advertises the tokens literally,
including STARTTLS if specified. The `LITERAL+` and `LITERAL-` tokens
also control framing. A list containing both fails loading unless
[`quirks.imap.conflicting_literals`](../fixture-format.md#server-quirks)
is true. Then both are advertised and the first one in the active
list determines the literal size rule.

- `list_children = true` adds `\HasChildren` or `\HasNoChildren` based
  on visible paths.
- `list_special_use = true` accepts `LIST "" "*" RETURN (SPECIAL-USE)`.
  The results include the same matches but omit the child flags.
- `list_suppress_flags` removes named role flags ignoring ASCII case.
- `list_unmarked_subtrees` adds `\UnMarked` at the named paths and
  below them. Match the decoded path's case exactly.

These options leave inferred `\Noselect` parents unchanged.
`fixtures/altibox.toml` combines all four with captured capability
lists. Use `--imaps-port 0 --tls-san imap.altibox.no` for an implicit
TLS client verifying that hostname.

### Literals

Send `{n}` followed by CRLF, wait for `+ Ready for literal data`, then
send exactly `n` octets and continue the command. End the command
itself with CRLF. This works for mailbox names, LOGIN arguments,
SEARCH strings, FETCH header names and the final APPEND message.

- Command lines and text literals share a 1 MiB budget and require
  UTF-8. Invalid UTF-8 gets tagged `BAD`. A synchronizing text literal
  over budget gets `BAD` before the continuation. A line too long to
  frame gets `* BYE`. The APPEND message has its own 25 MiB budget.
- With `LITERAL+`, send `{n+}` without waiting. `LITERAL-` permits the
  same form up to 4096 octets per literal. Both are off by default.
- If `{n+}` is disabled or exceeds the `LITERAL-` limit, the server
  consumes the data within its framing budget and replies `BAD`.
  Exceeding the `LITERAL-` limit on APPEND adds `[TOOBIG]`. Exceeding
  the framing budget with `{n+}` closes the connection with
  `* BYE [TOOBIG]`.

### IMAP quirks

The behaviour above is the default. Enable individual
[server quirks](../fixture-format.md#server-quirks) in `[quirks.imap]`
or use `quirks({ imap = { ... } })` in Lua. For example, add this
to `fixtures/imap-small.toml` to test two ways a client can get a
misleading success.

```toml
[quirks.imap]
omit_status_uidvalidity = true
close_without_expunge = true
```

Now `STATUS INBOX (MESSAGES UIDNEXT UIDVALIDITY)` succeeds with
`* STATUS "INBOX" (MESSAGES 2 UIDNEXT 3)`. SELECT still supplies the
missing UIDVALIDITY. After the STORE and CLOSE in the
[removal example](#close-and-uid-expunge), reselect INBOX and try
`UID SEARCH DELETED`. UID 1 is still there.

| Switch | Effect when true |
|---|---|
| `partial_status` | Skip unknown item names and ignore arguments after the first closed STATUS list. An empty or all-unknown list succeeds with `()`. A recognized HIGHESTMODSEQ in that list still enables CONDSTORE. |
| `omit_status_uidvalidity` | Leave UIDVALIDITY out of STATUS replies even for a valid request. Asking only for UIDVALIDITY returns `()`. |
| `close_without_expunge` | CLOSE succeeds and deselects without removing marked messages or advancing state. UID EXPUNGE still works. |
| `defer_read_updates` | Hold back unsolicited membership and flag changes during polls and reads. See the two-session example below. |
| `omit_header_separator` | Omit the final blank line from HEADER, RFC822.HEADER, HEADER.FIELDS, HEADER.FIELDS.NOT and numbered MIME sections. Keep the last field's line ending. Partial ranges and literal sizes use the shorter bytes. Complete messages, RFC822.SIZE and TEXT stay unchanged. |
| `reject_header_fields` | Return tagged BAD for the entire UID FETCH if it requests HEADER.FIELDS or HEADER.FIELDS.NOT, including PEEK and partial forms. The refusal precedes the Lua callback. Retry with BODY.PEEK[HEADER]. |
| `reject_non_sync_literals` | Advertise the configured capabilities but reject even permitted `{n+}` literals with tagged BAD. Normal framing limits apply. Retry with `{n}` and wait for the continuation. |
| `conflicting_literals` | Allow both LITERAL+ and LITERAL- in a capability list. The first controls the size rule. |
| `lenient_login` | In a single-account fixture, accept LOGIN with the password omitted or an unquoted password containing `*` or `%`. |
| `lenient_plain` | In a single-account fixture, accept AUTHENTICATE PLAIN with an empty password, a two-field `user\0password` payload, or spaces and irregular trailing padding in base64. The username must still be nonempty and the fields valid UTF-8. |

Both authentication switches preserve cancellation and the
[rejection password](#authentication). Neither changes AUTHENTICATE
LOGIN or bearer mechanisms. With multiple accounts both switches have
no effect.

To test `defer_read_updates`, select INBOX on two connections. On the
first, move UID 1 to Archive and mark UID 2 seen. On the second, NOOP gives
only its tagged OK. STATUS, UID SEARCH and UID FETCH see live data.
UID 2 still occupies sequence position 2 because the reader has yet
to see the removal. New arrivals follow the old slots.

Start IDLE on the reader to receive the pending changes after
`+ idling`, with UID 2 now at position 1. UID writes and APPEND also
deliver pending changes so the client can interpret their replies.
Reselecting replaces the old view. Rights announcements and disconnects
for stale selections still happen as usual.

### Testing retries and downloads

Use the [Lua UID FETCH callback](../lua.md#intercept-an-operation) to
return a tagged failure instead of message data. For example, this
fails the third valid UID FETCH across connections. Pending mailbox
updates wait for the next check.

```lua
on("imap", "UID FETCH", function(req)
    if req.call_index == 3 then
        return { status = "NO", message = "transient failure" }
    end
end)
```

Use [latency settings](../orchestration.md#inject-delays-and-failures)
to delay IMAP commands with `imap`. Fetching an attachment by numbered
part adds the attachment delay, including `attachment:<blob_id>`.
Fetching `BODY[]` or just the part's MIME headers skips that extra delay.

Inspect [IMAP request log entries](../request-log.md#imap) to distinguish
a metadata refresh from downloading bytes. Filter on `command` equal
to `UID FETCH` and check `detail.attrs` and `detail.body`. Header reads
count as bytes. BODYSTRUCTURE and RFC822.SIZE alone count as metadata.
One command produces one row regardless of the number of matching UIDs.
