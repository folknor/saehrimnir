-- Lua twin of ews-public-walk.toml, asserted equal by tests/ews.rs.
fixture { name = "ews-public-walk" }
account { id = "a", name = "user@example.com", is_personal = true, primary = true }
public_folder { id = "poll", display_name = "Polled mail" }

for _, item in ipairs {
    { id = "ten", subject = "Number ten", received_at = "2026-03-01T10:00:02Z",
      created_at = "2026-03-01T10:00:01Z", article_number = 10 },
    { id = "created", subject = "Creation time only", created_at = "2026-03-01T10:00:02Z",
      article_number = 20 },
    { id = "unnumbered", subject = "Unnumbered", received_at = "2026-03-01T10:00:02Z" },
    { id = "two", subject = "Number two", received_at = "2026-03-01T10:00:01Z", article_number = 2 },
    { id = "edge", subject = "Upper boundary", received_at = "2026-03-01T10:00:03Z", article_number = 1 },
} do
    item.folder_id = "poll"
    item.from = "author@example.com"
    public_item(item)
end
