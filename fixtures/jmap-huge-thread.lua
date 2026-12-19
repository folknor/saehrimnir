-- One Inbox thread of 500 messages with chained References headers.
-- Drives the thread-scale checks in tests/scale.rs.
fixture({ name = "jmap-huge-thread" })
account({ id = "account-1", name = "test@example.com" })
mailbox({ id = "mbx-inbox", name = "Inbox", role = "inbox" })
bulk_threads({ count = 1, messages_per_thread = 500, mailbox = "mbx-inbox", seed = 42 })
