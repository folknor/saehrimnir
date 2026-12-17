# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-442 CardDAV refuses a URL PHOTO alongside an inline PHOTO

- In `src/carddav/vcard.rs`, the second non-empty PHOTO in a PUT gets
  400 because the mock contact holds one photo. Bifrost's
  `research/bifrost/crates/carddav/src/vcard.rs` deliberately keeps
  the other representation when patching either `photo_url` or
  `photo`. Its `photo_patches_preserve_the_other_representation`
  test covers both forms on one card. Setting a URL on a card with
  an inline PHOTO, or uploading bytes on a URL-only card, therefore
  sends two PHOTO lines to the mock.
- Decide whether the CardDAV mock should represent both forms for
  Bifrost contact updates. The cases are reachable through Bifrost's
  API. Ratatoskr's current remote contact action in
  `crates/service/src/actions/contacts.rs` leaves both fields unset.
