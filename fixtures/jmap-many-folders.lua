fixture({ name = "jmap-many-folders" })
account({ id = "account-1", name = "test@example.com" })
mailbox({ id = "mbx-inbox", name = "Inbox", role = "inbox" })
bulk_mailboxes({ count = 1000, branching = 4, seed = 42 })
