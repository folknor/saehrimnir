# Lua scenarios

Use a `.lua` file to generate a large dataset or change the response
to a particular client operation. Both Lua and TOML support
[change steps](fixture-format.md#incremental-change-scripts) and
[request triggers](fixture-format.md#request-ordered-change-triggers-optional).
Choose those when the change needs to show up on other protocols.

## Fail the first query

Save this as `retry.lua` and pass `--fixture retry.lua`. The first
`Email/query` gets a JMAP method error. A retry sees the ten messages.

```lua
fixture({ name = "retry" })
account({ id = "a", name = "alice@example.com" })
mailbox({ id = "in", name = "Inbox", role = "inbox" })
bulk_emails({ count = 10, mailbox = "in" })

on("jmap", "Email/query", function(req)
    if req.call_index == 1 then
        return { status = "serverFail", message = "Try again" }
    end
    return nil
end)
```

Use parentheses around calls in this Lua dialect. Call `fixture` once
with `name` and optional `state`, and `account` at least once. Use one
builder call per repeated TOML table, for example `mailbox({...})`
for `[[mailbox]]`, `change({...})` for `[[change]]`. Settings such as
`smtp({...})` are separate calls. Use the [fixture fields](fixture-format.md)
and check spellings carefully. Extra keys can be ignored.

- Arrays are one-based tables, for example `mailbox_ids = {"in"}`.
  Nest `attachments = {{...}}` in an email. See
  [jmap-attach.lua](../fixtures/jmap-attach.lua).
- Quote reserved words as keys, for example `["end"] = "2026-02-01T12:00:00Z"`.
- Define accounts and mailboxes before any `change` that creates email.
  Use paths relative to the fixture file for `body_path` and `data_path`
  in `email`, `email_create` and `download`.
- Builders and hook registration run at load. Calling a builder inside
  a callback does not edit the live dataset.

## Server quirks

Call `quirks` once to enable persistent, fixture-wide exceptions.
For example, to register a Gmail watch without the initial notification
and receive later changes regardless of the watch filter, use

```lua
quirks({ gmail = { silent_watch = true, unfiltered_watch = true } })
```

See the [switch list and TOML equivalent](fixture-format.md#server-quirks).
Unknown keys in these tables fail loading. A reset keeps the switches
and clears the watch. Register it again for the next run.

## Generate bulk data

The following calls can follow the account and Inbox declarations above.

```lua
bulk_mailboxes({ count = 21, branching = 4, seed = 42 })
bulk_emails({ count = 500, mailbox = "mb-00", id_prefix = "archive" })
bulk_threads({ count = 10, mailbox = "in", messages_per_thread = 3 })
```

Each call requires an integer `count` from 0 through 10,000,000 and
accepts a repeatable `seed` (default 42). Give different `id_prefix`
values to calls that would produce duplicate ids.

For `bulk_threads`, let `m` be `messages_per_thread`. A call can generate
up to 10,000,000 messages (`count * m`) and up to 10,000,000 entries
across all `References` headers (`count * m * (m - 1) / 2`). Every reply
references all earlier messages in its conversation. For example, one
500-message thread generates 124,750 references. Size runs for available
memory even within these limits.

| Builder | Result | Options and defaults |
|---|---|---|
| `bulk_mailboxes` | A breadth-first tree on the primary account without roles. The example creates a root, four children and sixteen grandchildren. | `branching = 4` (at least 1), `id_prefix = "mb"` |
| `bulk_emails` | `count` single-message threads in the required `mailbox` id | `interval_seconds = 60`, `id_prefix = "bulk"` |
| `bulk_threads` | `count` conversations in the required `mailbox` id, with `Re:` subjects, In-Reply-To and References | `messages_per_thread = 3` (at least 1), `thread_interval_seconds = 3600` between starts, `reply_interval_seconds = 300` within a thread, `id_prefix = "thread"` |

Both message builders accept `start_at` (default `2026-01-01T00:00:00Z`),
including [relative times](fixture-format.md#timestamps). Mailbox, email
and thread indices start at zero and are padded to the digit count of
`count`. Thread messages append a one-based number padded to the width
of `messages_per_thread`. The first conversation above is `thread-00`,
with messages `thread-00-1` through `thread-00-3`.

## Intercept an operation

`on(protocol, command, function(req) ... end)` registers one callback
for an exact, case-sensitive pair. The last registration wins. Unknown
names can load without ever firing. HTTP paths in the request log are
different from the operation names below.

`req.call_index` starts at 1 for each pair and counts invocations across
all connections and accounts, including failures. A batch can invoke
several callbacks. [Reset](orchestration.md#reset-between-runs) rewinds
the counters but preserves Lua variables, including closure state.

Return `nil` or fall through for normal handling. An override table
`{status = "...", message = "..."}` replaces the operation's usual
response. Use strings, even for numeric codes. Missing or non-string
values default to `"BAD"` and `"scripted"`. See
[callback failures](fixture-format.md#lua-callback-execution-failures)
for invalid returns and execution errors.

| Protocol | Command and fields beyond `call_index` | Override result |
|---|---|---|
| `jmap` | Method name such as `Email/get`. Optional `account_id` and `ids` (string entries of the supplied array). | Method error with `type` and `description` |
| `imap` | `UID FETCH` only. `uid_set` and `attrs` are strings, `mailbox` is the selected mailbox id. | Tagged reply, e.g. `NO`, without FETCH data |
| `smtp` | [AUTH, MAIL, RCPT, DATA, DATA_END](protocols/smtp.md#fault-injection-lua-hooks) with `payload` | SMTP reply code, or use `{action = "drop", record = true}` to disconnect |
| `graph` | See below | Graph error code, HTTP 400 except `Authorization_RequestDenied` on `list_users` (403) |
| `gmail` | [Gmail hooks](protocols/gmail.md#lua-hooks) | Status plus optional `reason` |
| `gcal` | [Calendar hooks](protocols/gcal.md#lua-callbacks) | See Calendar error mapping |
| `people` | [People hooks](protocols/people.md) | HTTP 400 with the supplied reason |

### Graph commands

The fields below are strings when present. A question mark indicates
a field that can be absent, for example `folder` on an account-wide
message list. Commands grouped under the same field still have separate
counters.

| Commands | Extra fields |
|---|---|
| `list_folders`, `create_folder`, `rename_folder`, `move_folder`, `delete_folder`, `create_draft` | None |
| `get_folder`, `list_child_folders`, `delta_messages` | `folder` |
| `list_messages`, `list_contacts` | `folder?` |
| `get_message`, `get_message_value`, `patch_message`, `delete_message`, `move_message`, `send_message` | `message_id` |
| `get_profile` | `user?` |
| `list_users` | `search?`, `filter?`, `consistency_level?` |
| `list_categories`, `list_groups`, `list_member_of`, `list_calendars` | None |
| `get_category` | `category` |
| `get_group`, `list_group_members` | `group` |
| `get_calendar` | `calendar?` |
| `list_events`, `delta_events` | `calendar` |
| `get_event`, `rsvp` | `event` |
| `list_contact_folders`, `create_contact`, `update_contact`, `delete_contact` | None |
| `get_contact_folder`, `delta_contacts` | `folder` |
| `get_contact` | `contact`, `folder?` |
| `update_contact_photo` | `contact_id` |

### Delay or stop a run

```lua
on("graph", "list_messages", function(req)
    if req.call_index == 2 then
        wait(2500)
    end
end)
```

This delays the second matching operation, which may be a retry or
a different folder. The page token is unavailable. `wait(ms)` takes a
nonnegative finite number of milliseconds and drops the fractional
part. Other calls needing Lua queue behind it. Use
[`POST /test/latency`](orchestration.md#inject-delays-and-failures)
for general delays.

`mock_done()` requests normal shutdown (exit 0). `mock_fail("reason")`
prints the reason to stderr and exits nonzero. The first signal wins.
These calls request shutdown without interrupting the current Lua
function. They can also run at load time, so a harness should monitor
the process even after readiness.
