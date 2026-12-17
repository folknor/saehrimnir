# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-351 Graph calendar alias shadows a literal id

- The calendar loader accepts the id `default` on a calendar that is
  not the account's default. Graph lists the literal id but resolves
  it as an alias to the marked default, or to the first calendar.
- Decide how to keep the listed id addressable and cover the account
  with and without a marked default.

### B-352 Graph contact delta can lose rows during reset and bootstrap

- Unknown or evicted contact delta tokens return a fresh dump on the
  continuation URL. The dump cannot retract previously synced contacts.
  Check the consumer's reset behavior and define an explicit reset signal.
- A contact deleted between offset-paged bootstrap requests can shift
  a later untouched contact before the next offset and skip it. Cover
  this separately from a change to the default folder's identity.

### B-353 TOML group updates cannot clear mail

- Lua accepts `mail = false` as an explicit clear. TOML group updates
  deserialize `mail` as `Option<Option<String>>`, with no way to author the
  inner absence. Add an explicit TOML clear while retaining omission.

### B-354 JMAP surface still describes a Graph tombstone gap for moves

- The account-scoping section says Graph deltas for the source calendar or
  contact folder cannot report a record moved through JMAP as gone. The
  container delta walks recorded placement, so it can report a tombstone
  when the record's placement leaves that container.
- Verify both JMAP move paths against the Graph projections and correct the
  stale gap description in the JMAP surface.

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
