# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-347 Graph contact delta loses tombstones when the default folder changes

- A bare or default-alias contact delta continuation carries an account
  state but resolves its folder against the live fixture. If a script
  deletes the old default's contacts and replaces the folder, the next
  delta walks the new folder and misses the old contacts' tombstones.
- Define how continuations bind the default folder across changes to
  its identity, and cover the handoff from a previously synced default.

### B-348 Change scripts cannot clear a contact-folder parent

- The patch applier accepts a null `parent_folder_id`, but both Lua and
  TOML authoring collapse an omitted parent to "leave unchanged" and have
  no way to emit null. An existing child cannot be moved to the root.
- Give change scripts an explicit way to clear the parent and retain
  the omission semantics.

### B-349 People writes accept a display name they silently replace

- When given or family name is supplied, `WrittenName::parse` composes
  the display name from those fields. The writer also accepts an
  independently supplied `displayName`, so a conflicting display name
  is discarded even though the write succeeds.
- Decide how to handle conflicting display-name input while preserving
  writes that echo a fetched name.

### B-350 Graph's default contact-folder alias shadows a literal id

- The fixture accepts a folder whose id is `default`. Graph advertises
  that literal id in folder discovery when the folder is unmarked,
  then interprets it exclusively as the default alias on child and
  contact routes. Such a folder cannot be addressed through its listed id.
- Resolve the conflict between legal fixture ids and reserved aliases.


## Docs

### B-17 Remaining client rationale to verify

- Review the remaining contact compatibility rationale in the Graph,
  Google People, JMAP contacts and CardDAV source, tests and surface
  docs against `research/bifrost`. The reserved integration files,
  including `tests/graph.rs`, also retain client-use comments for their
  owners to verify.

### B-355 Graph reaction property PATCH acknowledges a write it drops

- Bifrost's `set_extended_property` builds a batched message PATCH for a
  supplied property value. The mock's `patch_message_core` recognizes
  `OwnerReactionType` and `ReactionsCount` and accepts them, but its
  extended-property write plan stores only reply-threading properties.
  A successful reaction PATCH therefore leaves the projected value unchanged.
- Decide whether to store or explicitly refuse these writes, and cover
  the chosen result through the batch route. Exchange behavior for
  direct writes of these two properties is unverified. Other unmodelled
  extended-property ids are already refused by the mock.
