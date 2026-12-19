-- Drives tests/backfill_race.rs.
--
-- Hold page two until history lists the tombstones. Both retired rows
-- still occupy their original inventory positions on that page.
fixture({ name = "backfill-stale-inventory", state = "stale" })
account({ id = "account-1", name = "test@example.com", primary = true })
account({ id = "account-2", name = "other@example.com" })
mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox", account_id = "account-1" })
bulk_emails({
    count = 4,
    mailbox = "mb-inbox",
    seed = 7,
    start_at = "2026-04-01T10:00:00Z",
    interval_seconds = 3600,
    id_prefix = "msg",
})

change({
    id = "retract",
    email_destroy = { "msg-1", "msg-0" },
    stale_inventory_transitions = 2,
})
change({
    id = "reissue",
    email_create = {
        {
            id = "msg-1", thread_id = "replacement",
            mailbox_ids = { "mb-inbox" },
            received_at = "2026-04-02T10:00:00Z",
            from = "sender@example.com", to = { "test@example.com" },
            subject = "Replacement", body_text = "A new lifetime.",
        },
    },
})
change({
    id = "expire",
    email_update = { { id = "msg-2", keywords = { "$flagged" } } },
})

announce({
    step = "retract",
    before = "GET /gmail/v1/users/me/messages",
    nth = 2,
    hold_until = "GET /gmail/v1/users/me/history",
})
