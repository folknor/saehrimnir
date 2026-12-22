# Protocol quirk handoff

Review of `033179e..efcd6a2`. These are proposals for the protocol pass.
The eight switches in [Server quirks](../docs/fixture-format.md#server-quirks)
are already implemented. In particular, skip Gmail watch delivery, EWS
move identities and conflicting IMAP literal capabilities.

## Adding a switch

Add a `pub snake_case_name: bool` field to the protocol's existing
`Quirks` struct in the file named under each heading. That field is the
option name in both languages. For example, a new `partial_status`
field would use `[quirks.imap]` with `partial_status = true` or
`quirks({ imap = { partial_status = true } })`. No registration or
loader edit is needed. No switch should take effect by default.

Read `fixture.quirks.imap.partial_status` on an existing guard, or
use `state.shared.baseline.quirks` for a handler that needs the
settings before locking. The settings are Copy. Pass the group or
specific flag down to helpers. Keep guards out of awaits and Lua calls.
No mutable process switch or per-connection counter is needed.

Document switches in the corresponding `docs/protocols/` page. Use
protocol-specific tests. Compare identical inputs with the switch off
and on, checking what the next read or sync sees after a success.
Keep account, ACL, transaction and notification boundaries unchanged.
Use independent switches when a client could reasonably handle one
failure and mishandle another.

## JMAP

Declare in `src/jmap.rs`. Use `tests/api.rs` and the relevant JMAP tests.

- **Stored keyword spelling** (pre-existing, see also efcd6a2 and
  7cc4083). In `src/jmap.rs`, make `Email/get` emit a single ASCII
  lowercase key per keyword by default. Collapse case variants for
  full JMAP maps on create, import and replacement. Opt in to today's
  spelling and coexisting case variants. Keep original fixture and
  Graph category spelling intact. Look at `serialize_email`,
  `create_keywords` and `apply_email_patch`. The patch helper also
  serves scripted updates and `src/jmap_submission.rs` success actions.
  Keep the script entry point available and scope JMAP-specific input
  changes to client calls. Always protect IMAP deletion visibility.
- **Case-sensitive member patches** (efcd6a2). In `src/jmap.rs`, let
  a differently cased removal miss or an add create another spelling.
  Under this switch distinct case paths can target separate entries.
  Combine with stored spelling to see the discrepancy. Preserve JSON
  pointer validation and mailbox id semantics.
- **Acknowledge and forget sharing** (abab635). In `src/jmap.rs`, accept
  whole `shareWith` and member or right paths without granting access.
  Check the client's readback and that IMAP ACLs never change.
- **Default malformed properties or ignore extras** (abab635).
  In `src/jmap.rs`, separate mailbox create defaults (bad optional
  role type, subscription or order, unsupported properties), accepting
  an out-of-range integer on Mailbox/set create or update, dropping
  unsupported Email/import properties, and treating a non-map keyword
  input as absent on create or import. Keep the existing
  `apply_mailbox_patch` fixture argument independent of the client switch.
- **Partial set success** (abab635). In `src/jmap.rs`, allow a malformed
  create or update bucket to behave as absent while valid siblings run,
  or an invalid emails map to return an empty import. Apply the same
  bucket option to CalendarEvent/set in `src/jmap_calendar/mod.rs` and
  ContactCard/set in `src/jmap_contacts.rs`. Preserve strict Identity/set
  and EmailSubmission/set, which already checked types. Keep destroy
  validation and state preconditions. Gate at callers or use a wrapper
  around `set_arguments` so strict consumers do not change.

## IMAP

Declare and implement in `src/imap.rs`. Use `tests/imap.rs` and
protocol-local tests of two selected sessions.

- **Partial STATUS** (e67bc39). Return only recognized items, possibly
  none, and ignore trailing arguments. Test that the client notices a
  missing UIDVALIDITY or UIDNEXT.
- **Permissive syntax** (e67bc39). Accept malformed LOGIN or PLAIN as
  a successful exchange for a single-account test peer. Keep explicit
  cancellation, the rejection password, and multi-account selection
  strict. This tests clients that use successful authentication as
  evidence of correctly formatted credentials.
- **CLOSE without expunge** (0ecc769). Deselect successfully with
  deleted messages left in a writable mailbox. Verify by reselecting.
- **Missing unsolicited updates** (1345f4c). Suppress changes at
  command boundaries, especially NOOP, until IDLE or reselection.
  Use `pending_updates` and `emit_updates`. Preserve the existing
  sequence-number snapshot, reset detection and rights checks.
- **Header framing** (a92496c, 3751a41). Omit the closing blank line
  on header and MIME sections, keeping literal counts and partial
  ranges accurate. Separately allow rejecting HEADER.FIELDS requests
  with tagged BAD for fallback testing. Keep the current parser and
  full RFC822 bytes.
- **Advertised but broken literal support** (6c83f19). In
  `read_framed_command`, reject non-synchronizing literals even with
  support advertised. Consume the framed data under existing limits
  and verify the next pipelined command. Capability lists already model
  servers that advertise no support.

## Graph

Declare in `src/graph/mod.rs`. Use `tests/graph.rs`. Cover direct and
batch paths wherever available, and both me and users routes.

- **Server accepts client category ids and renames** (88622d3,
  84e9836). In `src/graph/label_sync.rs`, separately accept a unique
  supplied id on POST and a valid displayName change on PATCH. Test
  reconciliation with the next list, including id allocation.
- **Lossy message categories** (1c0f0c6). In `src/graph/mail.rs`,
  ignore a malformed categories container or skip invalid members.
  Drop dollar-prefixed members instead of granting a second route to
  system flags. Check unrelated fields in the same PATCH.
- **Lossy event participants** (2141445). In `src/graph/calendar.rs`,
  skip unreadable attendees and default malformed optional type, name
  or RSVP fields on create and patch. Check the roster after a mixed
  valid and invalid write.
- **Unusual event spans and recurrence defaults** (1c0f0c6, 2141445).
  In `src/graph/calendar.rs`, accept a reversed timed event. Separately
  treat malformed optional recurrence selectors, interval or range
  fields as omitted, and let a numbered range with no usable count
  become unbounded. An absolute yearly pattern with a day but no month
  can separately omit BYMONTH, producing extra months. Use
  `check_graph_series` and `parse_graph_recurrence`. Test expansion in
  a bounded window with the normal recurrence limits.
- **Continuation loses page size** (1c0f0c6). In
  `src/graph/calendar.rs`, omit the requested page size on subsequent
  event and calendarView links. Preserve the local authority, account,
  calendar, view bounds and cursor. A client must follow the link even
  if the number of rows changes.

## EWS

Declare in `src/ews/mod.rs`. Use `tests/ews.rs`.

- **Message fields on legacy calendar and contact rows** (ea9ee48,
  c22588f). Restore From in `src/ews/public_mail.rs` for FindItem and
  From plus ToRecipients in `src/ews/mod.rs` for GetItem. Exercise
  default and explicit property requests. IsRead already had a guard.
- **Partial UpdateItem** (1c0f0c6). In `src/ews/mod.rs`, let
  `parse_item_change` skip an unknown action alongside a supported
  edit. Preserve namespace, SOAP structure, item identity, rights,
  and validation of recognized operations.

## Gmail

Declare in `src/gmail/mod.rs`. Use `tests/gmail.rs`.

- **Search by opaque label id** (2a7c568). In `src/gmail/search.rs`,
  resolve exact ids before display names. Include an id that is also
  another label's display name.
- **Ignore labelIds on list** (2a7c568). In `src/gmail/mail.rs`, apply
  this to both messages and threads, retaining q and account filters.
  Test clients that trust the selected label without checking results.
- **Invalid colors disappear** (2161135). In `src/gmail/mail.rs`,
  accept an incomplete or wrongly typed color as no color on create
  or a clear on update. Omission on PATCH should still keep the color.

## Google Calendar

Declare in `src/gcal/mod.rs`. Implement in `src/gcal/events.rs`
(2161135). Use `tests/gcal.rs`.

- Allow reversed spans and zero-day all-day events on create and
  patch. Equal timed endpoints already work. Check readback and
  bounded listing behaviour.
- Skip malformed attendees and treat an invalid organizer as missing
  on create or cleared on PATCH. Test valid siblings, wrong container
  types and instance PATCH. In `patch_instance`, ignoring a non-array
  attendee field should leave inherited responses alone.

## CalDAV

Declare in `src/caldav/mod.rs`. Pass settings from `handle_put` to
`src/caldav/ical.rs`. Use `tests/caldav.rs`.

- **Loss of unmodelled properties** (5d77bbf). Discard otherwise
  preserved ATTACH, URL and extension lines on successful PUT.
- **Loss of parameters** (fdfe354). Ignore unsupported parameters on
  modelled VEVENT properties in `check_event_params` and
  `parse_component`. Keep syntax and nesting checks.
- Exercise masters and detached instances. Check GET, REPORT and
  ETags against retained content. Keep shared residue tracking intact.

## Keep strict or use existing controls

- SMTP STARTTLS account reset and PLAIN versus bearer parsing, OAuth
  header ambiguity and undeclared token accounts, empty or wrong
  mailbox owners, cross-account restore checks and system keyword
  comparisons affect account identity, rights or visibility. A client
  test should never depend on receiving another account's data.
- Keep Graph allocation after validation. A sequence gap from a
  refused event is already testable with authored nonconsecutive ids.
  Keep the parsed body receipt flag. Its absence can be authored.
- Keep generated ids, scripted reservations, within-message attachment
  uniqueness, public ids and upload ids protected. An accidental clash
  can break unrelated later steps. The explicit cross-message collision
  already tests a client cache keyed by blob id.
- Keep file and spool protections, path resolution, bulk limits,
  loopback delivery, TLS and HTTP transport checks, media types,
  request logs, fixture identities, latency atomicity, and change
  attribution. These keep the harness and its observations reliable.
  Never send a paging client to a real provider.
- Keep malformed XML and unsupported component trees rejected.
  Selective loss tests a successful partial write without making
  tree traversal ambiguous. Keep JMAP state/type checks on preconditions
  and destroy lists so a malformed guard cannot cause a destructive write.
- Skip exact Graph error-code regressions and the People colon-id 404.
  These only change failure classification. Use existing error hooks
  where available or missing resources for ordinary failures. CardDAV,
  discovery and People otherwise changed logging or transport.
- Use existing IMAP/SMTP capability, LIST, EHLO and post-auth reply
  settings from c65c644 and 0f96731. Use Lua hooks for one-off failures,
  triggers for races, and admin controls for delays and open failures.
  No provider brand switch, dependency rollback or old parser is needed.
