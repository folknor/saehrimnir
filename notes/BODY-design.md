# BODY: body-model residues, design and chain

Transient. Tracks the chain for the BODY item (HTML bodies, raw-delivery
MIME parts, multi-address From, `body_path`, boundary stability, APPEND
byte limits, Graph draft marker, Gmail drafts / filters / vacation).

## Premise check (HEAD 7775b45)

- `fixture::Body` has one variant, `Text`; matched at 20 sites (IMAP 5,
  Gmail 5, Graph 2, search 1, JMAP 2, routes 1, tests 4).
- JMAP `Email/get` `htmlBody` is always `[]`; `create_body` drops the
  text/html leaf. bifrost `jmap sync/pim/body.rs` sends text + html under
  `multipart/alternative`; bifrost Graph `drafts.rs::insert_body` sends
  `body.contentType = "HTML"` whenever it has HTML, and its reader
  (`hydrate.rs::body_parts_from_graph_body`) takes the single body by
  `contentType`.
- Boundary: `=_saehrimnir_{id}_=`, two copies (imap.rs, gmail/mail.rs).
- bifrost IMAP fetches only `BODY.PEEK[]` and parses itself.

## Candidate shapes

A. Add `Body::Html` / `Body::Alternative` variants, keep per-protocol
   renderers. Each renderer grows the same three-way switch; the
   IMAP and Gmail trees stay hand-built twice. Rejected: the duplication
   is the defect class (boundary copies already drifted into two).
B. One canonical MIME part tree (`src/mime.rs`) built once from the
   Email: canonical fields -> leaf text, leaf html, alternative,
   mixed. Every projection walks it: IMAP `BODY[]` / `BODYSTRUCTURE` /
   `BODY[N]`, Gmail payload, JMAP `textBody` / `htmlBody` /
   `bodyValues`. Raw messages later get the same tree from a parse
   (link 2), so "raw paths deny parts JMAP reports" cannot recur.
   Chosen.
C. Store everything as raw bytes (render canonical once into raw, parse
   for every projection). Uniform, but loses the byte-stable canonical
   transcripts and makes every read a parse. Rejected.

`Body` becomes `{ text: Option<String>, html: Option<String> }` (at
least one present for authored mail; an empty raw body is text "").
Boundary derives from a content hash of the parts (text, html,
attachments), not the id: a cross-owner copy is byte-equal with no new
field, and a hash cannot collide with content in practice.

## Sparred rulings (session 01a23d5f-ced7-72a3-8f45-04b09c8c9f28)

- Boundary: bottom-up SHA-256 over subtype + rendered children (no
  ids), delimiter scan with counter retry.
- Part mapping: IMAP sections 1 / 1.1 / 1.2 / 2; Gmail "" / "0" /
  "0.0" / "0.1" / "1"; JMAP `textBody` = plain leaf only, `htmlBody` =
  HTML leaf only (bifrost ignores `type` when collecting values).
- Graph: HTML wins when stored (empty included); create honours
  `contentType`.
- `Email/set` create validates a grammar (core = plain | html |
  alternative(plain, html); optional mixed [core, blob attachments...])
  and refuses the rest; role by tree position, not type.
- Draft edit round trip (Email/get `bodyStructure` + `headers`, create
  accepting blob-carried body leaves) is link 1b, both halves together:
  it already fails for text-only drafts, so link 1 does not regress it.

## Chain

1. (landed) MIME tree + HTML body: `Body` struct, `src/mime.rs`,
   IMAP / Gmail / JMAP / Graph projections, JMAP create stores the html
   leaf, Graph JSON draft create stores `contentType: html`, fixture
   `body_html` in TOML + Lua, content-hash boundary. Closes gaps.md
   "Email/set create drops the HTML body part", TODO `body_html`, TODO
   boundary entry.
1b. Built the JMAP structured draft replacement. Requested `headers`
    and `bodyStructure` expose the shared tree and its account-scoped
    body blobs. Create carries existing UTF-8 body values and matching
    attachment MIME headers. Unedited convenience headers are decoded
    into their existing fixture fields and kept raw for wire rendering.
    Added the `EmailSubmission/query` filter subset the client uses to
    find pending or final submissions before editing. Closed the JMAP
    P2 structured-replacement row in notes/gaps.md.
    The header-only branch uses raw download, upload and import. Carry
    its import blob identity forward in link 2: bifrost only retires the
    old draft if `Email/import` reports the uploaded blob id. Before link
    2 the mock reported the generated message blob id, which bifrost
    treated as server-modified.
2. Built raw-delivery MIME parts and `body_path`. Mail-parser supplies
   the shared tree, decoded body values and attachment rows for JMAP,
   Gmail, Graph and IMAP. IMAP sections keep the original transfer
   encodings. TOML and Lua resolve complete UTF-8 `.eml` files
   relative to the fixture. The file is authoritative for message
   headers and MIME, so its body is mutually exclusive with the other
   authored body and attachment fields. The older `body_raw_bytes`
   spelling stays opaque to preserve malformed-MIME fixtures.
   Import reports the upload id when stored bytes match, supports
   download by that id, honors `receivedAt` and rejects stale
   `ifInState` as sent by bifrost's guarded header-only replacement.
   Raw attachment ids are derived from message id and parser part
   number. An attached message gets an IMAP envelope and part tree
   while its whole decoded message is one downloadable attachment.
   Closed the raw-delivery parts, `body_path` and Gmail raw snippet
   TODO entries. Binary attachment data works through transfer
   encoding. Byte-exact whole-message storage of unencoded non-UTF-8
   data remains with link 4, so imports repaired by the existing lossy
   conversion keep a generated blob id. Structured `Email/set` retains
   its link 1b grammar and blob carry rules.
3. Built ordered From and To lists on stored mail. JMAP create accepts
   multiple authors. TOML and Lua accept a From array alongside the
   legacy bare address and named table. Parsed deliveries retain all
   From and To mailboxes across fields and flatten address groups into
   the stored lists. IMAP ENVELOPE, generated From headers and JMAP
   reads carry the lists. Graph reads and From predicates use the first
   author because its message schema and bifrost hydration expose one
   From recipient. JMAP From sorting retains its first-address key,
   and the opaque raw fixture escape hatch retains its header-based
   JMAP projection. Closed the structured From and To gap.
4. Built byte-safe IMAP APPEND and a global 25 MiB
   `APPENDLIMIT=26214400`. Bifrost uses the numeric capability for a
   local preflight, so one ceiling suffices without a per-mailbox
   policy. The server refuses an oversized synchronizing message with
   tagged `NO [TOOBIG]` before requesting its bytes. APPEND frames the
   final message separately from the existing UTF-8 command and text
   literal budget. Plain IMAP literals carry non-NUL octets. Literal8
   would require advertising the broader BINARY extension, so NUL
   in a plain APPEND literal is refused.
   Raw RFC 822 storage and MIME wire sections now use byte buffers.
   IMAP FETCH, JMAP blob download, Gmail raw and Graph MIME reads keep
   the original bytes, while text fields still use their protocol
   projections. JMAP imports always retain the upload blob id.
   Closed the APPEND size and UTF-8 TODO and the IMAP gap reference.
5. Blocked on the EWS `Email` constructor. The planned generic
   single-value extended-property field needs an empty default in
   `src/ews/mod.rs::public_to_mailbox` when it synthesizes an
   email from a public item. ONEDRIVE owns that file. No implementation
   changes were made in this link attempt. Resume when the constructor
   can be updated with the field. The remaining work is to store the
   JSON create properties on `Email` and evaluate bifrost's
   `singleValueExtendedProperties/any(ep:ep/id eq ... and ep/value eq ...)`
   against a single property entry per match. Bifrost requests
   `$select=id,isDraft&$top=2` and requires exactly one draft and no
   next link. Cover the create and lookup together, including a
   nonmatch when the id and value appear on different entries.
6. Gmail drafts / filters / vacation (needs `src/gmail/mod.rs`
   registration, LISTENERS-owned).
