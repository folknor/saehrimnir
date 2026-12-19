-- 1,000 generated emails in Inbox. Drives the medium-scale checks in
-- tests/scale.rs.
fixture({ name = "jmap-medium" })
account({ id = "account-1", name = "test@example.com" })
mailbox({ id = "mbx-inbox", name = "Inbox", role = "inbox" })
bulk_emails({ count = 1000, mailbox = "mbx-inbox", seed = 42 })
