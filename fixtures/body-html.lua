-- Same scenario as fixtures/body-html.toml. Asserted equivalent
-- by tests/lua_fixture.rs.

fixture({
  name = "body-html",
})

account({
  id = "account-1",
  name = "test@example.com",
})

mailbox({
  id = "mbx-inbox",
  name = "Inbox",
  role = "inbox",
  sort_order = 0,
})

email({
  id = "email-alt",
  mailbox_ids = {"mbx-inbox"},
  from = "alice@example.com",
  to = {"bob@example.com"},
  subject = "Alternative",
  received_at = "2026-01-15T10:00:00Z",
  message_id = {"<email-alt@example.com>"},
  body_text = "Plain version.",
  body_html = "<p>HTML version.</p>",
})

email({
  id = "email-html",
  mailbox_ids = {"mbx-inbox"},
  from = "alice@example.com",
  to = {"bob@example.com"},
  subject = "HTML only",
  received_at = "2026-01-15T11:00:00Z",
  message_id = {"<email-html@example.com>"},
  body_html = "<p>Only HTML.</p>",
})

email({
  id = "email-mixed",
  mailbox_ids = {"mbx-inbox"},
  from = "alice@example.com",
  to = {"bob@example.com"},
  subject = "Rich with attachment",
  received_at = "2026-01-15T12:00:00Z",
  message_id = {"<email-mixed@example.com>"},
  body_text = "See attached.",
  body_html = "<p>See <b>attached</b>.</p>",
  attachments = {
    {
      blob_id = "blob-att-mixed",
      name = "sample.txt",
      content_type = "text/plain",
      disposition = "attachment",
      data_path = "blobs/sample.txt",
    },
  },
})
