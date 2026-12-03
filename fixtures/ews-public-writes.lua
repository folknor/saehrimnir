-- Lua twin of ews-public-writes.toml, field for field. Asserted to load
-- to the same Fixture by tests/ews.rs, which is what pins the
-- public_folder / public_item builders to the TOML tables.

fixture({ name = "ews-public-writes" })

account({ id = "account-primary", name = "user@example.com", primary = true })

local all = { read = true, create_contents = true, modify = true, delete = true }

public_folder({ id = "pf-rw", display_name = "Shared Mail", folder_class = "IPF.Note", effective_rights = all })
public_folder({ id = "pf-rw2", display_name = "Archive", folder_class = "IPF.Note", effective_rights = all })
public_folder({ id = "pf-ro", display_name = "Notices" })
public_folder({
    id = "pf-nodrop",
    display_name = "No Drop",
    effective_rights = { read = true, modify = true, delete = true },
})
public_folder({ id = "pf-cal", display_name = "Team Calendar", folder_class = "IPF.Appointment", effective_rights = all })

public_item({
    id = "pi-rw-1",
    folder_id = "pf-rw",
    subject = "Quarterly numbers",
    from = "finance@example.com",
    body_text = "See attached.",
    received_at = "2026-03-01T09:00:00Z",
    categories = { "Blue & Green" },
    attachments = {
        { blob_id = "att-rw-1", name = "sample.txt", content_type = "text/plain", data_path = "blobs/sample.txt" },
    },
})
public_item({
    id = "a&b",
    folder_id = "pf-rw",
    subject = "Escaped id",
    from = "ops@example.com",
    received_at = "2026-03-01T10:00:00Z",
    is_read = true,
    flagged = true,
})
public_item({
    id = "pubitem-5",
    folder_id = "pf-ro",
    subject = "Read-only notice",
    from = "facilities@example.com",
    received_at = "2026-03-01T11:00:00Z",
})
public_item({
    id = "pi-cal-1",
    folder_id = "pf-cal",
    subject = "Offsite",
    from = "events@example.com",
    received_at = "2026-03-01T12:00:00Z",
})
