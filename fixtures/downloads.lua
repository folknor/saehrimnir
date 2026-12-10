-- Same scenario as fixtures/downloads.toml. Asserted equivalent
-- by tests/downloads.rs.

fixture({
  name = "downloads",
})

account({
  id = "account-1",
  name = "user@example.com",
})

mailbox({
  id = "mbx-inbox",
  name = "Inbox",
  role = "inbox",
  sort_order = 0,
})

email({
  id = "email-maildrop",
  mailbox_ids = {"mbx-inbox"},
  from = "alice@example.com",
  to = {"user@example.com"},
  subject = "Field video",
  received_at = "2026-01-15T10:00:00Z",
  message_id = {"<email-maildrop@example.com>"},
  body_text = "Download: https://maildrop.test/files/clip/clip.mov",
})

download({
  id = "sample",
  name = "sample.txt",
  data_path = "blobs/sample.txt",
  content_type = "text/plain",
})

download({
  id = "clip",
  name = "clip.mov",
  size = 3145728,
  content_type = "video/quicktime",
})

download({ id = "cut", size = 100, truncate_at = 40 })

download({ id = "gone", size = 10, status = 410 })

download({ id = "slow", size = 10, latency_ms = 50 })
