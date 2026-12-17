# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-266 ContactCard/query lacks structured-name comparators

- RFC 9610 section 3.3.2 recommends support for `name/given`,
  `name/surname`, and `name/surname2`. ContactCard/query rejects
  all three. The shared contact has a display name and
  CardDAV-specific N residue, with no shared structured-name model.

### B-267 ContactCard/query lacks date filters

- RFC 9610 section 3.3.1 defines `createdBefore`, `createdAfter`,
  `updatedBefore`, and `updatedAfter`. The query parser rejects them.
  Use the same optional instants as the date comparators, with
  exclusive Before, inclusive After, and missing dates matching neither.

### B-257 Synthesized CalDAV email alarms omit required delivery fields

- Fixture and JMAP email alerts can synthesize `ACTION:EMAIL` and a
  trigger, but carry no recipient or message fields. The generated
  VALARM has no ATTENDEE, DESCRIPTION or SUMMARY. CalDAV-authored
  alarms can carry these fields and already round-trip them verbatim.
- Define how the fixture can author those fields and how an email
  alert from a surface without those fields should project to CalDAV.

### B-286 IMAP mailbox names lack modified UTF-7 on the wire

- The IMAP4rev1 mock frames UTF-8 mailbox names as astrings, while the
  client decodes mailbox names as modified UTF-7. A literal ampersand
  also needs an escape in modified UTF-7, even in an ASCII name.
- Carry one codec through the mailbox arguments and replies without
  changing which projected names own the UIDVALIDITY keys.

### B-287 Graph contact creation resolves the default folder before locking

- The folder lookup in `create_contact_impl` drops its read guard
  before the write. A change of the default or deletion of the selected
  folder between the two guards can detach lookup from the write's
  fixture image.
- Keep folder resolution and contact creation under one write guard.

### B-288 Whole-fixture rewind can exhaust the UIDVALIDITY epoch

- Advance of the opt-in epoch on `POST /test/fixture/reset` uses the
  pre-rewind high-water value. Once that value reaches the largest
  wire integer, the baseline validity cannot be added to it.
- Preflight the rewind before resetting the cursor, fixture or other
  volatile state, and return an exhaustion error if no value fits.

## DAV follow-ups

### B-245 CalDAV scheduling capability in the OPTIONS DAV header

- RFC 6638 section 2 advertises `calendar-auto-schedule` on resources
  with scheduling operations or properties. The mock exposes a subset
  of scheduling through principal properties and the outbox POST.
  Its OPTIONS DAV header only advertises `1, calendar-access`.
  Decide what capability can be advertised for this subset and which
  resources should carry it.
- Footprint: CalDAV OPTIONS, scheduling discovery tests and the CalDAV
  surface contract.

## Docs

### B-17 Remaining "the client" density

- Several dozen "the client" mentions remain across `src/` and `tests/`,
  judged explanatory by the agents but not each re-verified. Sweep once
  the per-protocol items above have landed.
- Footprint: all of `src/` and `tests/` (run last, alone).
