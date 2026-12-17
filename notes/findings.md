# Findings

Open defects and smells found while working other items. Remove an
entry once it closes; rewrite a narrowed one to its residue.

## F1. The tree is not formatter-clean

`brokkr fmt --check` reports pre-existing formatting drift, Rust source
and test files included (met while landing `.gitattributes` in 26aeae8).
`brokkr check` does not run the formatter, so the drift accumulates
unseen. Fix: run `brokkr fmt` over the whole tree in a commit of its
own, at a moment no other work is in flight, since it touches files
across every area.

## F10. `[[send_as]]` normalization folds whole addresses

`normalize_send_as` in `src/fixture.rs` keys row uniqueness and the
"is this the account's own address" test on the whole address folded
to lower case. `EmailSubmission/set` now judges coverage as addr-specs
(`jmap_identity::identity_permits`: local part exact once unquoted), so
the two disagree. An account `Sales@example.com` with an authored row
`sales@example.com` suppresses the synthesized primary, yet that row
cannot authorize `From: Sales@example.com`; a quoted spelling of the
account's own address (`"sales"@example.com`) instead yields two rows
for one mailbox. The `[[account]] name` check rejecting any `*` also
refuses concrete local parts such as `a*b` and `"*"`. Fix: primary
inference by mailbox equality (`jmap_identity::same_mailbox`), a
decision on what row uniqueness means (the same rows key Gmail
`sendAs` resources by address, so this is a Gmail decision too), and
the wildcard check as "bare `*` local part" via `AddrSpec`.

## F11. Two addr-spec parsers

`src/jmap_identity.rs` (`AddrSpec`, the JMAP identity coverage rule and
envelope bracket check) and `src/smtp_path.rs` (SMTP `MAIL FROM` /
`RCPT TO` paths, landed by the SMTP recipients work in 05407a1) each
parse the RFC 5321 Mailbox grammar. The SMTP one validates address literals strictly (IPv4,
IPv6, tagged) and keeps spelling; the JMAP one is lenient on literals
and decodes the local part. Fold them into one mailbox parser that
returns both the spelling and the decoded local part, with the path
syntax (brackets, source route, `Postmaster`) staying in
`smtp_path.rs`.

## F30. A JSON Graph draft does not join its parent's conversation

A JSON draft created with the reply-threading properties
(`String 0x1042` / `String 0x1039`) carries In-Reply-To / References
but keeps `thread_id` = its own id, so the reply (and its Sent copy)
stays a singleton in Graph `conversationId`, JMAP `Thread/get` and
Gmail `threadId`, while the raw-MIME draft carrying the same headers
joins through `Fixture::reply_thread`. Joining at create (never on
PATCH, which leaves the conversation fixed) is the mock's own stated
model of Exchange. It was left out of the threading change only
because the contract lists which server-created messages join a thread:
`reference/fixture-format.md` "Threading" and the caller list in the
`Fixture::reply_thread` doc comment (`src/fixture.rs`), both owned by
concurrent work at the time. Fix: call `reply_thread` in
`create_draft_core` (`src/graph/mail.rs`) and add the JSON draft to both
lists, then drop the coverage-limit bullet in
`reference/ratatoskr-graph-surface.md` "Reply threading" and the gap
note on `create_draft_core`.

## F31. A Graph-edited draft changes bytes under its JMAP and Gmail ids

A Graph threading write (PATCH or property DELETE) changes a draft's
header block in place. IMAP is covered (the message takes a fresh UID
in every mailbox), but the Email id, the JMAP whole-message `blobId`
derived from it and the Gmail message id stay, so a JMAP or Gmail
client that cached the bytes holds stale content under an id RFC 8621
treats as immutable, and Gmail history records no event for a
header-only edit (it derives events from lifetimes and labels). The
proper shape is a stable Graph draft handle over replaceable message
content (a content edit retires one Email and creates another, Graph
keeps addressing the draft by its handle), which changes the fixture
identity model in `src/fixture.rs` and the JMAP / Gmail contracts.

## F32. Graph message PATCH silently drops draft content and unmodelled extended properties

`patch_message_core` / `apply_graph_message_patch`
(`src/graph/mail.rs`) apply only `isRead`, `flag.flagStatus`,
`categories` and the reply-threading properties. bifrost's Graph
`draft_update` PATCHes `subject`, `body`, `from` and the recipient
lists (`message_from_draft_patch`), and its generic
`set_extended_property` PATCHes arbitrary `singleValueExtendedProperties`
ids; the mock answers 200 and stores none of it, so a saved draft edit
reads back unchanged. Fix: store or refuse every draft field the
structured create already parses (judged against `$draft` like the
threading gate), and decide whether unmodelled extended properties are
stored as pairs (which would change the `graph_extended_properties`
field doc in `src/fixture.rs`) or refused.

## F50. A non-UTF-8 SMTP AUTH continuation closes the connection silently

After a `334` challenge, `Conn::cmd_auth` in `src/smtp.rs` still reads
the SASL continuation into a `String`. Invalid UTF-8 produces
`InvalidData`, which ends the connection without an AUTH failure reply.
Read the continuation as bytes and reject an undecodable response with
a fixed syntax reply while keeping the session open. The continuation
carries credentials and must stay out of the request log.
