-- Lua twin of ews-public-pim.toml, asserted equal by tests/ews.rs.
fixture { name = "EWS public calendar and contacts" }
account { id = "primary", name = "user@example.test" }

public_folder { id = "calendar", display_name = "Team calendar", folder_class = "IPF.Appointment.Team" }
public_folder { id = "contacts", display_name = "Team contacts", folder_class = "IPF.Contact" }

public_event {
    id = "master", folder_id = "calendar", kind = "recurring_master",
    start = "2026-06-01T09:00:00Z", ["end"] = "2026-06-01T10:00:00Z",
    subject = "Team & planning", location = "Meeting room",
    recurrence = { pattern = "daily", interval = 1, count = 2 },
}
public_event {
    id = "occ&1", folder_id = "calendar", kind = "occurrence", master_id = "master",
    original_start = "2026-06-01T09:00:00Z",
    start = "2026-06-01T09:00:00Z", ["end"] = "2026-06-01T10:00:00Z",
    subject = "Team & planning",
}
public_event {
    id = "exc", folder_id = "calendar", kind = "exception", master_id = "master",
    original_start = "2026-06-02T09:00:00Z",
    start = "2026-06-02T13:00:00Z", ["end"] = "2026-06-02T14:00:00Z",
    subject = "Team & planning", body_text = "Moved to the afternoon.", time_zone = "Europe/Oslo",
}
public_event {
    id = "all-day", folder_id = "calendar",
    start = "2026-06-02", ["end"] = "2026-06-03",
    time_zone = "America/New_York", is_all_day = true, subject = "Offsite",
}

public_contact {
    id = "ada", folder_id = "contacts", display_name = "Ada & Grace",
    given_name = "Ada", surname = "Lovelace", notes = "Call after 10.",
    company_name = "Engine", job_title = "Programmer",
    emails = {
        { key = "EmailAddress1", value = "/o=Example/cn=Ada", routing_type = "EX" },
        { key = "EmailAddress2", value = "ada@example.test", routing_type = "SMTP" },
    },
    phones = { { key = "BusinessPhone", value = "+47 555 0100" } },
    addresses = { { key = "Business", street = "First & Main", city = "Oslo" } },
}
public_contact {
    id = "grace", folder_id = "contacts", display_name = "Grace Hopper",
    emails = { { key = "EmailAddress1", value = "grace@example.test" } },
}
public_contact { id = "list", folder_id = "contacts", display_name = "Distribution list", distribution_list = true }
