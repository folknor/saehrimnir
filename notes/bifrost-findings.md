# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-311 Graph draft creation resolves its mailbox before locking

- `create_draft_impl` in `src/graph/mail.rs` resolves the Drafts-role
  mailbox or the first account mailbox under a read guard. JSON and raw
  MIME creation each take a later write guard and use the old id. A
  mailbox deletion or fixture reset between the guards can leave the
  draft and its UID assigned to a mailbox absent from the live fixture.
- Keep mailbox resolution inside the draft creation write guard for
  both body types.

### B-312 ContactCard/query rejects the AND filter sent by scoped contact search

- The JMAP contact search builds an AND FilterOperator over `text` and
  `inAddressBook` when given an address book. `src/jmap_contacts.rs`
  treats the operator's keys as unsupported filter conditions, so
  the scoped search fails with `unsupportedFilter`.
- Handle the operator shape and compose it with the supported
  conditions. Cover the address-book-scoped search request.

### B-313 People contact writes lose given and family name boundaries

- `src/people/contacts.rs` joins given and family names into
  `display_name` on write and splits on the last word on read. Given
  `Mary Ann` and family `van der Berg` return as given `Mary Ann van der`
  and family `Berg`. A family-only `Smith` returns as a given name.
- Preserve the supplied name parts through a People write and read.

### B-314 Default contact folder rules disagree across account and mutation paths

- Fixture normalization allows one default across the entire fixture,
  so two accounts cannot each declare one. Scripted contact-folder
  creation accepts another default without the load-time check.
- Bare Graph creation falls back to the first folder when there is no
  default, while the explicit `default` alias returns 404 and bare
  `contacts/delta` returns an empty page. The contact can be created
  successfully without appearing in that delta feed.
- Decide the per-account resolution rule and apply it consistently to
  loading, scripted mutations and the relevant Graph routes.

### B-307 Explicit zero disables the opt-in IMAP UIDVALIDITY rewind epoch

- The CLI accepts `--uidvalidity-epoch 0` and promises reset will advance
  UIDVALIDITY. `Fixture::rewound` treats zero as the disabled sentinel,
  so a reconnecting client can see the same validity with different UIDs.
- Distinguish absence from an explicit zero and pin the resulting reset
  behavior on the wire.

### B-308 IMAP LIST ignores the hierarchy reference and percent wildcard

- `cmd_list` discards the reference operand. `pattern_matches` supports
  exact and leading or trailing star matching, with no percent wildcard.
- Implement the RFC 3501 LIST reference and pattern semantics on decoded
  paths, preserving personal and other-users namespace boundaries.

## DAV follow-ups

### B-303 Mock outbox cannot stage a per-recipient scheduling response

- The explicit CalDAV RSVP outbox always returns an empty HTTP 200.
  The client also reads per-recipient `schedule-response` XML and
  can stop before persisting PARTSTAT when the organizer's delivery
  fails. The mock can currently exercise only the empty-success path.
- Stage per-recipient response bodies for explicit outbox tests.

## Docs

### B-291 Source comments cite client crate paths that do not resolve

- `src/jmap_calendar/jscalendar.rs` names
  `crates/jmap/src/calendar_sync/payload.rs`, which neither the bifrost
  checkout nor the sibling ratatoskr tree has. `src/gcal/events.rs`
  (twice), `src/gcal/mod.rs` and `src/templates.rs` cite
  `<ratatoskr>/crates/...` files the same way. `src/graph/drive.rs`
  cites a path that exists today.
- Reword each to name the client behaviour directly, per the B-16
  ruling, and check the surviving citations before keeping any.
- Footprint: those four source files.

### B-17 Remaining "the client" density

- Several dozen "the client" mentions remain across `src/` and `tests/`,
  judged explanatory by the agents but not each re-verified. Sweep once
  the per-protocol items above have landed.
- Footprint: all of `src/` and `tests/` (run last, alone).
