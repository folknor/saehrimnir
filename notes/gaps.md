# sæhrimnir gap analysis: bifrost wire surface vs mock coverage

What bifrost's client can put on the wire that the mock does not fully
serve. Source of truth is bifrost's own repository; the vendored
`research/bifrost/crates/*` (gitignored) is a convenience copy that can
lag it, so check a claim against the real repository before acting on it. Only current gaps belong here; actionable ones are filed
in `bz`.

## IMAP: only IDLE announces external mailbox changes (accepted)

IDLE diffs the session's announced view on entry and on wake. NOOP and
other command boundaries emit no catch-up notifications, and UID
command responses use live sequence numbers, which can disagree with
the client's last announced map. Command-boundary announcements are
deferred because bifrost's FETCH and STORE consumers drop unrelated
unsolicited FETCH responses (bifrost#9).

## CalDAV: scheduling delivery (deliberate slice)

The mock serves explicit RSVP discovery, logs outbox replies and can
serve fixture-authored scheduling responses. Scheduling delivery and
the inbox are outside the modeled surface. See
[the CalDAV scheduling contract](../docs/protocols/caldav.md#scheduling).
