-- Lua twin of quirks.toml for tests/step.rs. Declare quirks last to
-- exercise load-time validation of already built change steps.
fixture({ name = "quirks" })
account({ id = "a", name = "a@example.org" })
mailbox({ id = "in", name = "Inbox", role = "inbox", sort_order = -1 })

local sample = {
    blob_id = "shared", name = "sample.txt",
    content_type = "text/plain", data_path = "blobs/sample.txt"
}
email({
    id = "first", mailbox_ids = {"in"}, received_at = "2026-01-15T10:00:00Z",
    body_text = "First copy", attachments = {sample}
})
email({
    id = "second", mailbox_ids = {"in"}, received_at = "2026-01-15T11:00:00Z",
    body_text = "Different bytes", attachments = {{
        blob_id = "shared", name = "message.eml",
        content_type = "message/rfc822", data_path = "body-raw.eml"
    }}
})
download({ id = "cut", size = 100, truncate_at = 0 })

change({
    id = "change",
    mailbox_create = {{id = "extra", name = "Extra", sort_order = 9007199254740992}},
    mailbox_update = {{id = "in", sort_order = -2}},
    email_create = {{
        id = "third", mailbox_ids = {"in"}, received_at = "2026-01-15T12:00:00Z",
        body_text = "Another copy", attachments = {sample}
    }}
})

quirks({
    fixture = { out_of_range_sort_order = true, duplicate_attachment_ids = true },
    downloads = { truncate_at_zero = true }
})
