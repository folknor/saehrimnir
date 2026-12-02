-- IMAP UID-space reset scenario. The Lua spelling of
-- `imap-uid-reset.toml` (see its header for what each step stages);
-- asserted equivalent in `tests/lua_fixture.rs`.

fixture({ name = "imap-uid-reset", state = "uidreset-0" })
account({ id = "account-1", name = "test@example.com" })

mailbox({ id = "mbx-inbox", name = "Inbox", role = "inbox", sort_order = 0 })
mailbox({ id = "mbx-archive", name = "Archive", role = "archive", sort_order = 1 })

email({
    id = "email-001",
    mailbox_ids = { "mbx-inbox" },
    received_at = "2026-01-15T10:00:00Z",
    from = "alice@example.com",
    to = { "test@example.com" },
    subject = "First",
    body_text = "First message.",
    message_id = { "<001@example.com>" },
})

email({
    id = "email-002",
    mailbox_ids = { "mbx-inbox" },
    received_at = "2026-01-15T11:00:00Z",
    from = "bob@example.com",
    to = { "test@example.com" },
    subject = "Second",
    body_text = "Second message.",
    message_id = { "<002@example.com>" },
})

email({
    id = "email-003",
    mailbox_ids = { "mbx-inbox" },
    received_at = "2026-01-15T12:00:00Z",
    from = "carol@example.com",
    to = { "test@example.com" },
    subject = "Third",
    body_text = "Third message, original bytes.",
    message_id = { "<003@example.com>" },
})

email({
    id = "email-archived",
    mailbox_ids = { "mbx-archive" },
    received_at = "2026-01-10T09:00:00Z",
    from = "dave@example.com",
    to = { "test@example.com" },
    subject = "Old",
    body_text = "Archived message.",
    message_id = { "<archived@example.com>" },
})

change({ id = "expunge-middle", email_destroy = { "email-002" } })

change({
    id = "rebuild-inbox",
    email_create = {
        {
            id = "email-003-rebuilt",
            mailbox_ids = { "mbx-inbox" },
            received_at = "2026-01-15T12:00:00Z",
            from = "carol@example.com",
            to = { "test@example.com" },
            subject = "Third",
            body_text = "Third message, rebuilt bytes.",
            message_id = { "<003@example.com>" },
        },
    },
    email_destroy = { "email-003" },
    mailbox_reset_uids = { "mbx-inbox" },
})

change({ id = "reset-twice", mailbox_reset_uids = { "mbx-inbox", "mbx-inbox" } })
