# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-430 CardDAV inline PHOTO refuses agreeing TYPE and MEDIATYPE hints

- In `src/carddav/vcard.rs`, `parse_photo` counts TYPE and MEDIATYPE
  values together and refuses an inline PHOTO carrying more than one
  with "more than one media type", even when they name the same type
  (`TYPE=PNG` beside `MEDIATYPE=image/png`). A writer emitting both
  forms for compatibility is refused although nothing conflicts.
- Decide whether hints that normalize to one type should be accepted
  and only a real disagreement refused. Cover agreeing and disagreeing
  pairs in `tests/carddav.rs`.
