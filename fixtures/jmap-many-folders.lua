-- 1,000 generated folders in a four-way tree, plus Inbox. Drives the
-- folder-scale checks in tests/scale.rs.
fixture({ name = "jmap-many-folders" })
account({ id = "account-1", name = "test@example.com" })
mailbox({ id = "mbx-inbox", name = "Inbox", role = "inbox" })
bulk_mailboxes({ count = 1000, branching = 4, seed = 42 })
