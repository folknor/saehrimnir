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
1b. JMAP draft edit round trip (notes/gaps.md JMAP P2 row).
2. Raw deliveries: parse raw_bytes into the same tree (mail-parser),
   attachments + has_attachment from it; IMAP BODYSTRUCTURE/BODY[N],
   Gmail payload, JMAP attachments, Graph hasAttachments all agree.
   `body_path` lands here (load .eml into raw_bytes).
3. Multi-address `from` (`Vec<Address>`), raw `to` keeps all.
4. IMAP APPEND byte-safe framing (raw slot `Vec<u8>`), APPENDLIMIT.
5. Graph single-value extended properties slot + `$filter` lambda.
6. Gmail drafts / filters / vacation (needs `src/gmail/mod.rs`
   registration, LISTENERS-owned).
