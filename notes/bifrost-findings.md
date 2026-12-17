# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-386 Graph mailbox-scoped routes expose events in a deleted calendar

- CalDAV collection DELETE unlists a calendar and retains its events
  for MKCALENDAR restoration. Graph's mailbox-scoped event lookup
  matches retained events by account and event id without checking
  that the collection is live. Its write-role check allows an absent
  calendar, so PATCH, DELETE and RSVP can change those retained rows.
- Decide when mailbox-scoped Graph routes should hide events in an
  unlisted calendar and cover what reappears after restoration.

### B-400 Sparse JMAP contact patches depend on lossless read projections

- `apply_contact_patch` in `src/jmap_contacts.rs` builds a card with
  `card_map`, overlays the patch and reparses it. An asymmetric
  projection can therefore change fields omitted from the patch.
  The address list now stays as stored when omitted because the
  `private` context cannot distinguish two stored spellings.
- Cover preservation of untouched fields when exercising the contact
  fixtures. Check whether other fields should be held directly while
  keeping the joint interpretation of organizations and titles.
