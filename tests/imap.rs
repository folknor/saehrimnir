#![allow(clippy::unwrap_used)]

//! End-to-end IMAP initial sync over a duplex stream against the
//! canonical fixture.

use std::sync::Arc;

use saehrimnir::{fixture, imap, lua};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

async fn run_with_fixture(script: &[u8]) -> String {
    run_with_fixture_path("fixtures/jmap-small.toml", script).await
}

async fn run_with_fixture_path(path: &str, script: &[u8]) -> String {
    run_with_loaded_fixture(fixture::load(std::path::Path::new(path)).unwrap(), script).await
}

async fn run_with_loaded_fixture(fix: fixture::Fixture, script: &[u8]) -> String {
    let fix = saehrimnir::shared::handle(fix);
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });

    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();

    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

/// Inventory reads can request ENVELOPE and MODSEQ in the same FETCH
/// after SELECT reports HIGHESTMODSEQ.
#[tokio::test]
async fn uid_fetch_envelope_and_modseq() {
    let script = b"\
        a1 LOGIN \"alice\" \"hunter2\"\r\n\
        a2 SELECT \"INBOX\"\r\n\
        a3 UID FETCH 1 (UID FLAGS ENVELOPE RFC822.SIZE MODSEQ)\r\n\
        a4 LOGOUT\r\n";
    let out = run_with_fixture(script).await;

    // The attr list parses (no BAD) and the fetch completes.
    assert!(out.contains("a3 OK UID FETCH completed\r\n"), "got: {out}");

    // ENVELOPE: quoted date, subject, from/to address structures
    // `(name adl mailbox host)`, and message-id.
    assert!(out.contains("ENVELOPE (\""), "envelope missing: {out}");
    assert!(out.contains("\"Hello\""));
    assert!(out.contains("((NIL NIL \"alice\" \"example.com\"))"));
    assert!(out.contains("((NIL NIL \"bob\" \"example.com\"))"));
    assert!(out.contains("\"<email-001@example.com>\""));

    // CONDSTORE per-message modseq, non-zero (RFC 7162 mod-sequence values are non-zero).
    assert!(out.contains("MODSEQ (1)"));
}

#[tokio::test]
async fn status_rejects_the_whole_invalid_request_before_enabling_condstore() {
    let out = run_with_fixture(
        b"a LOGIN u p\r\nb SELECT INBOX\r\n\
          c STATUS INBOX (MESSAGES HIGHESTMODSEQ SIZE)\r\n\
          d STATUS INBOX (HIGHESTMODSEQ) (UNSEEN)\r\n\
          e STATUS INBOX (UIDNEXT) junk\r\n\
          f STATUS INBOX ()\r\n\
          g STATUS INBOX(MESSAGES)\r\n\
          h STATUS Missing (UNKNOWN)\r\n\
          i UID STORE 1 +FLAGS.SILENT (\\Seen)\r\n\
          j STATUS INBOX (unseen RECENT messages)\r\n\
          k LOGOUT\r\n",
    )
    .await;
    for tag in ["c", "d", "e", "f", "g", "h"] {
        assert!(out.contains(&format!("\r\n{tag} BAD STATUS")), "{out}");
    }
    assert!(!out.contains(" FETCH "), "CONDSTORE enabled: {out}");
    assert_eq!(out.matches("* STATUS ").count(), 1, "{out}");
    assert!(
        out.contains(
            "i OK UID STORE completed\r\n* STATUS \"INBOX\" (UNSEEN 1 RECENT 0 MESSAGES 2)\r\nj OK"
        ),
        "{out}"
    );
}

/// Exercises the legacy whole-message initial-sync transcript.
#[tokio::test]
async fn full_initial_sync_transcript() {
    let script = b"\
        a1 CAPABILITY\r\n\
        a2 LOGIN \"alice\" \"hunter2\"\r\n\
        a3 ENABLE QRESYNC\r\n\
        a4 LIST \"\" \"*\"\r\n\
        a5 STATUS \"INBOX\" (MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ)\r\n\
        a6 STATUS \"Archive\" (MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ)\r\n\
        a7 SELECT \"INBOX\"\r\n\
        a8 UID SEARCH ALL\r\n\
        a9 UID FETCH 1:* (UID FLAGS INTERNALDATE BODY.PEEK[])\r\n\
        a10 UID FETCH 1:* (FLAGS) (CHANGEDSINCE 0)\r\n\
        a11 UID FETCH 1:* (FLAGS) (CHANGEDSINCE 1)\r\n\
        a12 CLOSE\r\n\
        a13 LOGOUT\r\n";
    let out = run_with_fixture(script).await;

    // Greeting.
    assert!(out.starts_with("* OK saehrimnir IMAP4rev1 ready\r\n"));

    // Capability + auth.
    assert!(
        out.contains(
            "* CAPABILITY IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL APPENDLIMIT=26214400\r\n"
        )
    );
    assert!(out.contains("a1 OK CAPABILITY completed\r\n"));
    assert!(out.contains(
        "a2 OK [CAPABILITY IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL APPENDLIMIT=26214400] LOGIN completed\r\n"
    ));
    assert!(out.contains("* ENABLED QRESYNC\r\n"));
    assert!(out.contains("a3 OK ENABLE completed\r\n"));

    // LIST emits both fixture mailboxes.
    assert!(out.contains("* LIST (\\Inbox) \"/\" \"INBOX\"\r\n"));
    assert!(out.contains("* LIST (\\Archive) \"/\" \"Archive\"\r\n"));
    assert!(out.contains("a4 OK LIST completed\r\n"));

    // STATUS for both. The canonical fixture has 2 emails in inbox,
    // 0 in archive.
    assert!(out.contains(
        "* STATUS \"INBOX\" (MESSAGES 2 UNSEEN 2 UIDNEXT 3 UIDVALIDITY 1 HIGHESTMODSEQ 1)\r\n"
    ));
    assert!(out.contains(
        "* STATUS \"Archive\" (MESSAGES 0 UNSEEN 0 UIDNEXT 1 UIDVALIDITY 1 HIGHESTMODSEQ 1)\r\n"
    ));

    // SELECT INBOX.
    assert!(out.contains("* 2 EXISTS\r\n"));
    assert!(out.contains("* OK [UIDVALIDITY 1]"));
    assert!(out.contains("a7 OK [READ-WRITE] SELECT completed\r\n"));

    // UID SEARCH ALL returns 1 2 (both UIDs ascending).
    assert!(out.contains("* SEARCH 1 2\r\n"));
    assert!(out.contains("a8 OK UID SEARCH completed\r\n"));

    // UID FETCH emits one * <seq> FETCH per message.
    assert!(out.contains("* 1 FETCH ("));
    assert!(out.contains("* 2 FETCH ("));
    assert!(out.contains("UID 1 FLAGS"));
    assert!(out.contains("UID 2 FLAGS"));
    assert!(out.contains("BODY[] {"));
    assert!(out.contains("a9 OK UID FETCH completed\r\n"));

    // CONDSTORE flag resync. CHANGEDSINCE 0 returns everything;
    // CHANGEDSINCE 1 returns nothing (modseq pinned at 1).
    assert!(out.contains("a10 OK UID FETCH completed\r\n"));
    let after_a10 = out.find("a10 OK").unwrap();
    let pre_a10 = &out[..after_a10];
    assert!(pre_a10.matches("FLAGS").count() > 0);
    let between = &out[after_a10..out.find("a11 OK").unwrap()];
    // Between a10 and a11, no fresh "* N FETCH" should appear because
    // CHANGEDSINCE 1 matches nothing.
    assert!(!between.contains("* 1 FETCH"));
    assert!(!between.contains("* 2 FETCH"));

    // CLOSE returns to Authenticated; LOGOUT closes.
    assert!(out.contains("a12 OK CLOSE completed\r\n"));
    assert!(out.contains("* BYE saehrimnir signing off\r\n"));
    assert!(out.contains("a13 OK LOGOUT completed\r\n"));
}

/// IDLE is advertised in CAPABILITY and rejected outside the Selected
/// state. The mutation-driven IDLE round-trip (an idling client
/// observing EXISTS / EXPUNGE on a state advance) lives in
/// `tests/push.rs`, where the IMAP connection can share a `PushHub`
/// with the test-admin step trigger.
#[tokio::test]
async fn idle_advertised_and_requires_select() {
    let out =
        run_with_fixture(b"a1 CAPABILITY\r\na2 LOGIN \"u\" \"p\"\r\na3 IDLE\r\na4 LOGOUT\r\n")
            .await;
    assert!(
        out.contains(" IDLE "),
        "IDLE advertised in CAPABILITY: {out:?}"
    );
    assert!(
        out.contains("a3 BAD IDLE requires SELECT first"),
        "IDLE before SELECT must be rejected: {out:?}"
    );
}

/// Verifies the BODY[] literal block byte count is correct - if the
/// announced size doesn't match the bytes that follow, real IMAP
/// clients hang.
#[tokio::test]
async fn body_literal_size_is_byte_accurate() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1 (BODY.PEEK[])\r\n\
        q LOGOUT\r\n";
    let out = run_with_fixture(script).await;

    let body_start = out.find("BODY[] {").expect("BODY[] in output");
    let size_start = body_start + "BODY[] {".len();
    let size_end = out[size_start..].find('}').unwrap() + size_start;
    let size: usize = out[size_start..size_end].parse().unwrap();
    let payload_start = size_end + 3; // "}\r\n"
    let payload = &out[payload_start..payload_start + size];

    // Headers we know we synthesize.
    assert!(payload.contains("MIME-Version: 1.0\r\n"), "{payload:?}");
    assert!(payload.contains("Content-Type: text/plain; charset=utf-8\r\n"));
    assert!(payload.contains("\r\n\r\n"), "header/body boundary missing");
    // The fixture body for email-001 is "First message body."
    assert!(payload.ends_with("First message body."));
    // The byte after the literal payload should close the FETCH item
    // with `)\r\n`.
    let trailer = &out[payload_start + size..payload_start + size + 3];
    assert_eq!(trailer, ")\r\n", "literal length off by some bytes");
}

async fn run_with_attach_fixture(script: &[u8]) -> String {
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/jmap-attach.toml")).unwrap(),
    );
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });

    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();

    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

#[tokio::test]
async fn imap_multipart_email_emits_boundary_and_attachment_part() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1 (BODY.PEEK[])\r\n\
        d UID FETCH 1 (BODYSTRUCTURE)\r\n\
        e UID FETCH 1 (BODY.PEEK[1] BODY.PEEK[2] BODY.PEEK[2.MIME])\r\n\
        q LOGOUT\r\n";
    let out = run_with_attach_fixture(script).await;

    // Multipart wire body: top-level Content-Type and boundary marker.
    // The boundary is content-derived (`src/mime.rs`), never the id.
    let body_marker = "BODY[] {";
    let body_start = out.find(body_marker).expect("BODY[] in output");
    let after = &out[body_start..];
    let boundary = header_boundary(after, "multipart/mixed");
    assert!(boundary.starts_with("=_saehrimnir_") && !boundary.contains("email-001"));
    assert!(after.contains(&format!("--{boundary}\r\n")));
    assert!(after.contains("Content-Disposition: attachment; filename=\"sample.txt\""));
    assert!(after.contains(&format!("--{boundary}--\r\n")));

    // BODYSTRUCTURE: nested multipart shape, naming the same boundary.
    assert!(out.contains("BODYSTRUCTURE ((\"TEXT\" \"PLAIN\""));
    assert!(out.contains("\"BASE64\""));
    assert!(out.contains(&format!("\"MIXED\" (\"BOUNDARY\" \"{boundary}\")")));

    // BODY[1] = text body, BODY[2] = base64-encoded attachment, BODY[2.MIME] = part headers.
    assert!(out.contains("BODY[1] {"));
    assert!(out.contains("See attached."));
    assert!(out.contains("BODY[2] {"));
    assert!(out.contains("BODY[2.MIME] {"));
}

/// The `boundary="..."` of the first `Content-Type: <mime>;` field in `s`.
fn header_boundary<'a>(s: &'a str, mime: &str) -> &'a str {
    let field = format!("Content-Type: {mime}; boundary=\"");
    let start = s.find(&field).expect("multipart Content-Type") + field.len();
    let len = s[start..].find('"').expect("closing quote");
    &s[start..start + len]
}

async fn run_with_body_html_fixture(script: &'static [u8]) -> String {
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/body-html.toml")).unwrap(),
    );
    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

/// The response of the command tagged `tag` (its untagged lines up to
/// and including the tagged completion).
fn tagged_section<'a>(out: &'a str, prev_tag: &str, tag: &str) -> &'a str {
    let start = out.find(&format!("\r\n{prev_tag} OK")).expect("prev tag") + 2;
    let end = out.find(&format!("\r\n{tag} OK")).expect("tag");
    &out[start..end]
}

#[tokio::test]
async fn imap_html_bodies_render_alternative_html_only_and_nested_sections() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1 (BODY.PEEK[] BODYSTRUCTURE BODY.PEEK[1] BODY.PEEK[2] BODY.PEEK[2.MIME])\r\n\
        d UID FETCH 2 (BODY.PEEK[] BODYSTRUCTURE)\r\n\
        e UID FETCH 3 (BODY.PEEK[] BODYSTRUCTURE BODY.PEEK[1.2] BODY.PEEK[1.2.MIME] BODY.PEEK[2] BODY.PEEK[3])\r\n\
        q LOGOUT\r\n";
    let out = run_with_body_html_fixture(script).await;

    // Plain + HTML: multipart/alternative, plain first; sections 1 / 2.
    let alt = tagged_section(&out, "b", "c");
    let b = header_boundary(alt, "multipart/alternative");
    assert!(alt.contains(&format!(
        "--{b}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\nPlain version.\r\n--{b}\r\nContent-Type: text/html; charset=utf-8\r\n"
    )));
    assert!(alt.contains(&format!(
        "BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"8BIT\" 14 1)(\"TEXT\" \"HTML\" (\"CHARSET\" \"utf-8\") NIL NIL \"8BIT\" 20 1) \"ALTERNATIVE\" (\"BOUNDARY\" \"{b}\") NIL NIL NIL)"
    )));
    assert!(alt.contains("BODY[1] {14}\r\nPlain version."));
    assert!(alt.contains("BODY[2] {20}\r\n<p>HTML version.</p>"));
    assert!(alt.contains("BODY[2.MIME] {"));
    assert!(alt.contains(
        "Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n"
    ));

    // HTML only: a single text/html leaf, no multipart.
    let html = tagged_section(&out, "c", "d");
    assert!(html.contains("Content-Type: text/html; charset=utf-8\r\n"));
    assert!(!html.contains("multipart/"));
    assert!(html.contains("BODYSTRUCTURE (\"TEXT\" \"HTML\""));

    // Plain + HTML + attachment: mixed( alternative, attachment ), each
    // multipart with its own boundary; 1.2 is the HTML leaf, 2 the
    // attachment, 3 does not exist.
    let mixed = tagged_section(&out, "d", "e");
    let outer = header_boundary(mixed, "multipart/mixed");
    let inner = header_boundary(mixed, "multipart/alternative");
    assert_ne!(outer, inner);
    assert!(mixed.contains("BODYSTRUCTURE (((\"TEXT\" \"PLAIN\""));
    assert!(mixed.contains(&format!(
        "\"ALTERNATIVE\" (\"BOUNDARY\" \"{inner}\") NIL NIL NIL)(\"TEXT\" \"PLAIN\" (\"NAME\" \"sample.txt\")"
    )));
    assert!(mixed.contains(&format!(
        "\"MIXED\" (\"BOUNDARY\" \"{outer}\") NIL NIL NIL)"
    )));
    assert!(mixed.contains("BODY[1.2] {27}\r\n<p>See <b>attached</b>.</p>"));
    assert!(mixed.contains("BODY[1.2.MIME] {"));
    assert!(mixed.contains("BODY[2] {"));
    assert!(mixed.contains("BODY[3] NIL"));
}

#[tokio::test]
async fn deterministic_two_runs_emit_identical_bytes() {
    // The byte-determinism contract: same fixture, same script -> same
    // bytes out. The IMAP path threads through timestamp formatting
    // (INTERNALDATE, Date:) which is the most likely place to drift if
    // someone accidentally pulls in `Timestamp::now()`.
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1:* (UID FLAGS INTERNALDATE BODY.PEEK[])\r\n\
        q LOGOUT\r\n";
    let a = run_with_fixture(script).await;
    let b = run_with_fixture(script).await;
    assert_eq!(a, b);
}

// ── Reactive-callback tests ────────────────────────────────────────

async fn run_with_lua_scenario(scenario: &str, imap_script: &[u8]) -> String {
    let (fix, dispatcher) = lua::load_source_with_dispatcher(scenario, "@cb-test").unwrap();
    let fix = saehrimnir::shared::handle(fix);
    let dispatcher = Some(Arc::new(dispatcher));
    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(
            server,
            imap::Handles {
                dispatcher,
                ..imap::Handles::new(fix)
            },
            &mut rx,
        )
        .await
    });
    client.write_all(imap_script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

#[tokio::test]
async fn uid_fetch_callback_overrides_with_tagged_no() {
    // Scenario: third UID FETCH returns NO. First two pass through
    // to the default handler (which emits FETCH responses).
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
        on("imap", "UID FETCH", function(req)
            if req.call_index == 3 then
                return { status = "NO", message = "transient failure" }
            end
        end)
    "#;
    let imap_script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c1 UID FETCH 1 (UID)\r\n\
        c2 UID FETCH 1 (UID)\r\n\
        c3 UID FETCH 1 (UID)\r\n\
        c4 UID FETCH 1 (UID)\r\n\
        q LOGOUT\r\n";
    let out = run_with_lua_scenario(scenario, imap_script).await;

    // Calls 1 and 2: default (FETCH untagged + tagged OK).
    assert!(out.contains("c1 OK UID FETCH completed"), "got: {out:?}");
    assert!(out.contains("c2 OK UID FETCH completed"));
    // Call 3: overridden to NO, no FETCH untagged emitted.
    assert!(
        out.contains("c3 NO transient failure"),
        "missing override on call 3: {out:?}"
    );
    // Call 4: back to default behaviour.
    assert!(out.contains("c4 OK UID FETCH completed"));
}

#[tokio::test]
async fn uid_fetch_callback_pass_through_returns_default() {
    // Scenario registers a handler but it always returns nil -
    // every FETCH should behave normally.
    let scenario = r#"
        fixture({ name = "passthrough" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
        on("imap", "UID FETCH", function(req)
            -- always pass through
            return nil
        end)
    "#;
    let imap_script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1 (UID)\r\n\
        q LOGOUT\r\n";
    let out = run_with_lua_scenario(scenario, imap_script).await;
    assert!(out.contains("* 1 FETCH (UID 1)"));
    assert!(out.contains("c OK UID FETCH completed"));
}

#[tokio::test]
async fn uid_fetch_callback_sees_request_fields() {
    // Scenario inspects req.uid_set, req.attrs, req.mailbox and
    // emits a status that echoes them back. Validates that the
    // dispatcher populates the req table with the IMAP-specific
    // fields the protocol layer pushes.
    let scenario = r#"
        fixture({ name = "echo" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
        on("imap", "UID FETCH", function(req)
            return {
                status = "NO",
                message = "set=" .. req.uid_set ..
                    " attrs=" .. req.attrs ..
                    " mb=" .. req.mailbox,
            }
        end)
    "#;
    let imap_script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1:5 (UID FLAGS)\r\n\
        q LOGOUT\r\n";
    let out = run_with_lua_scenario(scenario, imap_script).await;
    assert!(
        out.contains("c NO set=1:5 attrs=(UID FLAGS) mb=mb-inbox"),
        "got: {out:?}"
    );
}

#[tokio::test]
async fn uid_fetch_no_handler_passes_through_silently() {
    // Scenario has a dispatcher (it's a Lua scenario) but no
    // on("imap", "UID FETCH", ...) registered. Should behave
    // identically to a TOML scenario.
    let scenario = r#"
        fixture({ name = "no-handler" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
    "#;
    let imap_script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1 (UID)\r\n\
        q LOGOUT\r\n";
    let out = run_with_lua_scenario(scenario, imap_script).await;
    assert!(out.contains("* 1 FETCH (UID 1)"));
    assert!(out.contains("c OK UID FETCH completed"));
}

async fn run_with_imap_small(script: &[u8]) -> String {
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/imap-small.toml")).unwrap(),
    );
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });

    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();

    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

/// `fixtures/imap-small.toml` is the M8 IMAP smoke fixture. It mirrors
/// jmap-small.toml (same two messages, same Message-IDs, same thread
/// shape) but adds IMAP-native coverage: $seen on email-001,
/// $flagged on email-002. This test asserts the keyword -> flag
/// projection and the resulting UNSEEN counter.
#[tokio::test]
async fn imap_small_fixture_projects_seen_and_flagged() {
    let script = b"\
        a1 LOGIN \"u\" \"p\"\r\n\
        a2 STATUS \"INBOX\" (MESSAGES UNSEEN UIDNEXT)\r\n\
        a3 SELECT \"INBOX\"\r\n\
        a4 UID FETCH 1:* (UID FLAGS)\r\n\
        a5 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;

    // STATUS: 2 messages, 1 unseen (only email-002 lacks $seen).
    assert!(out.contains("* STATUS \"INBOX\" (MESSAGES 2 UNSEEN 1 UIDNEXT 3)\r\n"));

    // FETCH FLAGS: UID 1 has \Seen, UID 2 has \Flagged.
    assert!(out.contains("* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n"));
    assert!(out.contains("* 2 FETCH (UID 2 FLAGS (\\Flagged))\r\n"));
    assert!(out.contains("a4 OK UID FETCH completed\r\n"));
}

/// Each IMAP command appends a `(protocol="imap", command, detail)`
/// entry to the shared request log. Verifies UID FETCH lands as
/// `"UID FETCH"` rather than the raw `"UID"` verb so test assertions
/// can target the issued sub-command.
#[tokio::test]
async fn imap_dispatch_records_request_log_entries() {
    use saehrimnir::request_log::RequestLog;

    let log = RequestLog::default();
    let log_clone = log.clone();
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/imap-small.toml")).unwrap(),
    );

    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(
            server,
            imap::Handles {
                request_log: log_clone,
                ..imap::Handles::new(fix)
            },
            &mut rx,
        )
        .await
    });

    let script = b"\
        a1 CAPABILITY\r\n\
        a2 LOGIN \"u\" \"p\"\r\n\
        a3 SELECT \"INBOX\"\r\n\
        a4 UID FETCH 1:* (UID)\r\n\
        a5 LOGOUT\r\n";
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();

    let snapshot = log.snapshot();
    let commands: Vec<&str> = snapshot
        .iter()
        .map(|e| {
            assert_eq!(e.protocol, "imap");
            e.command.as_str()
        })
        .collect();
    assert_eq!(
        commands,
        ["CAPABILITY", "LOGIN", "SELECT", "UID FETCH", "LOGOUT"]
    );
}

/// `UID FETCH` log rows expose `detail.attrs` (parsed FETCH item
/// list) and `detail.body` (true when any item asks for message
/// bytes). Lets a steady-state delta test soften to "no body
/// refetch" while still permitting flag-only reconciliation.
#[tokio::test]
async fn imap_uid_fetch_log_distinguishes_body_from_metadata() {
    use saehrimnir::request_log::RequestLog;

    let log = RequestLog::default();
    let log_clone = log.clone();
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/imap-small.toml")).unwrap(),
    );

    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(
            server,
            imap::Handles {
                request_log: log_clone,
                ..imap::Handles::new(fix)
            },
            &mut rx,
        )
        .await
    });

    let script = b"\
        a1 LOGIN \"u\" \"p\"\r\n\
        a2 SELECT \"INBOX\"\r\n\
        a3 UID FETCH 1:* (UID FLAGS INTERNALDATE)\r\n\
        a4 UID FETCH 1 (UID BODY.PEEK[])\r\n\
        a5 UID FETCH 1 (UID FLAGS) (CHANGEDSINCE 0)\r\n\
        a6 UID FETCH 1 (body.peek[]<00.4> BODY[]<4.4>)\r\n\
        a7 UID FETCH 1 (FLAGS BODY.PEEK[]<0.0>)\r\n\
        a8 UID FETCH 1 (rfc822 rfc822.header rfc822.text BODY.PEEK[] BODY.PEEK[HEADER] BODY.PEEK[TEXT])\r\n\
        a9 UID FETCH 1 (BODY.PEEK[HEADER.FIELDS ({4}\r\nFrom \"To\")])\r\n\
        a10 LOGOUT\r\n";
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();

    let fetches: Vec<_> = log
        .snapshot()
        .into_iter()
        .filter(|e| e.command == "UID FETCH")
        .collect();
    assert_eq!(fetches.len(), 7);
    // A literal header name survives into the logged item list.
    assert_eq!(
        fetches[6].detail["attrs"],
        serde_json::json!(["BODY[HEADER.FIELDS (FROM TO)]"])
    );

    // Metadata-only fetch.
    let attrs0: Vec<&str> = fetches[0].detail["attrs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(attrs0, ["UID", "FLAGS", "INTERNALDATE"]);
    assert_eq!(fetches[0].detail["body"], serde_json::json!(false));

    // Body fetch.
    let attrs1: Vec<&str> = fetches[1].detail["attrs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(attrs1, ["UID", "BODY[]"]);
    assert_eq!(fetches[1].detail["body"], serde_json::json!(true));

    // Modifier list (CHANGEDSINCE) doesn't perturb attrs/body.
    let attrs2: Vec<&str> = fetches[2].detail["attrs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(attrs2, ["UID", "FLAGS"]);
    assert_eq!(fetches[2].detail["body"], serde_json::json!(false));

    assert_eq!(
        fetches[3].detail["attrs"],
        serde_json::json!(["BODY[]<0.4>", "BODY[]<4.4>"])
    );
    assert_eq!(fetches[3].detail["body"], serde_json::json!(true));
    assert_eq!(fetches[4].detail["attrs"], serde_json::json!([]));
    assert_eq!(fetches[4].detail["body"], serde_json::json!(false));

    let names = [
        "RFC822",
        "RFC822.HEADER",
        "RFC822.TEXT",
        "BODY[]",
        "BODY[HEADER]",
        "BODY[TEXT]",
    ];
    assert_eq!(fetches[5].detail["attrs"], serde_json::json!(names));
    assert_eq!(fetches[5].detail["body"], serde_json::json!(true));
    let out = String::from_utf8(buf).unwrap();
    let (_, response) = out.split_once("a7 BAD").unwrap();
    let (response, _) = response.split_once("a8 OK UID FETCH completed").unwrap();
    for (alias, body) in names[..3].iter().zip(&names[3..]) {
        let literal = |name| {
            let (_, rest) = response.split_once(&format!(" {name} {{")).unwrap();
            let (size, bytes) = rest.split_once("}\r\n").unwrap();
            &bytes.as_bytes()[..size.parse::<usize>().unwrap()]
        };
        assert_eq!(literal(alias), literal(body), "{alias}");
        // The structured render path includes the separator line too.
        if *body == "BODY[HEADER]" {
            assert!(literal(body).ends_with(b"\r\n\r\n"));
        }
    }
}

// ── UID STORE / COPY / EXPUNGE persistence ─────────────────────────

/// `UID STORE +FLAGS (\Seen)` now persists. A subsequent
/// `UID FETCH (FLAGS)` against the same connection sees the flag,
/// closing the v0 "no-op writeback" gap. `imap-small.toml` starts
/// with email-002 carrying only `$flagged`; after the store both
/// `\Seen` and `\Flagged` are present.
#[tokio::test]
async fn uid_store_persists_across_fetches() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID STORE 2 +FLAGS (\\Seen)\r\n\
        d UID FETCH 2 (UID FLAGS)\r\n\
        e LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("c OK UID STORE completed"));
    // Post-store FETCH on the same connection sees both flags.
    let post = out
        .split("c OK UID STORE completed")
        .nth(1)
        .expect("post-store transcript present");
    assert!(
        post.contains("* 2 FETCH (UID 2 FLAGS (\\Flagged \\Seen))"),
        "post-store FETCH missing combined flags: {post:?}"
    );
}

/// `UID COPY <set> "Archive"` adds the target mailbox to the
/// matched email's `mailbox_ids`. After SELECT-ing Archive the
/// copied email is visible there too. `imap-small.toml` already
/// declares an `Archive` mailbox.
#[tokio::test]
async fn uid_copy_makes_email_visible_in_target_mailbox() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID COPY 1 \"Archive\"\r\n\
        d SELECT \"Archive\"\r\n\
        e UID FETCH 1:* (UID)\r\n\
        f LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    // COPYUID (RFC 4315): Archive's UIDVALIDITY, source UID 1, the
    // UID the copy was assigned in Archive.
    assert!(
        out.contains("c OK [COPYUID 1 1 1] UID COPY completed\r\n"),
        "{out}"
    );
    // Archive's first SELECT now reports EXISTS 1 (was 0); FETCH
    // returns the copied email.
    assert!(out.contains("d OK [READ-WRITE] SELECT completed"));
    let post_select = out
        .split("d OK")
        .nth(1)
        .expect("post-Archive SELECT transcript");
    assert!(
        post_select.contains("* 1 FETCH (UID 1)"),
        "Archive missing copied email after UID COPY: {post_select:?}"
    );
}

/// Copying to an unknown mailbox returns `NO [TRYCREATE]`, mirroring
/// real IMAP. The fixture is left unchanged.
#[tokio::test]
async fn uid_copy_unknown_mailbox_returns_no_trycreate() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID COPY 1 \"Nope\"\r\n\
        d LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("c NO [TRYCREATE]"), "got: {out:?}");
}

#[tokio::test]
async fn close_silently_expunges_and_retires_uids_for_resync() {
    let out = run_with_imap_small(
        b"a LOGIN u p\r\n\
          b ENABLE QRESYNC\r\n\
          c SELECT INBOX\r\n\
          d UID COPY 1 Archive\r\n\
          e UID STORE 1:* +FLAGS (\\Deleted)\r\n\
          f CLOSE\r\n\
          g SELECT INBOX (QRESYNC (1 3 1:2))\r\n\
          h SELECT Archive\r\n\
          i UID SEARCH DELETED\r\n",
    )
    .await;
    assert!(
        out.contains("e OK UID STORE completed\r\nf OK CLOSE completed\r\n"),
        "{out}"
    );
    let reopen = window(&out, "f", "g");
    assert!(reopen.contains("* 0 EXISTS\r\n"), "{out}");
    assert!(reopen.contains("[UIDNEXT 3]"), "{out}");
    assert!(reopen.contains("[HIGHESTMODSEQ 4]"), "{out}");
    assert!(reopen.contains("* VANISHED (EARLIER) 1:2\r\n"), "{out}");
    // The other membership survives, including the shared flag.
    assert!(out.contains("* SEARCH 1\r\ni OK"), "{out}");
}

#[tokio::test]
async fn close_expunges_only_marked_mail_after_select() {
    let out = run_with_imap_small(
        b"a LOGIN u p\r\n\
          b SELECT INBOX\r\n\
          c UID STORE 1 +FLAGS (\\Deleted)\r\n\
          d EXAMINE INBOX\r\n\
          e CLOSE\r\n\
          f SELECT INBOX\r\n\
          g CLOSE extra\r\n\
          h UID SEARCH DELETED\r\n\
          i CLOSE\r\n\
          j SELECT INBOX\r\n\
          k UID SEARCH ALL\r\n",
    )
    .await;
    assert!(out.contains("e OK CLOSE completed\r\n"), "{out}");
    assert!(out.contains("g BAD "), "{out}");
    assert!(
        out.contains("* SEARCH 1\r\nh OK UID SEARCH completed\r\ni OK CLOSE completed\r\n"),
        "{out}"
    );
    assert!(out.contains("* SEARCH 2\r\nk OK"), "{out}");
}

#[tokio::test]
async fn close_and_store_recognize_mixed_case_fixture_flags() {
    let fixture = lua::load_source(
        r#"
        fixture({ name = "flags" })
        account({ id = "a", name = "a@example.com" })
        mailbox({ id = "m", name = "Inbox", role = "inbox" })
        for i = 1, 2 do
            email({ id = "e" .. i, mailbox_ids = {"m"},
                    received_at = "2026-01-15T10:00:00Z", body_text = "message",
                    keywords = {"$Deleted", "$Seen"} })
        end
        "#,
        "@flags",
    )
    .unwrap();
    let out = run_with_loaded_fixture(
        fixture,
        b"a LOGIN u p\r\n\
          b SELECT INBOX\r\n\
          c UID FETCH 1 FLAGS\r\n\
          d UID STORE 1 -FLAGS (\\Deleted)\r\n\
          e UID SEARCH DELETED\r\n\
          f CLOSE\r\n\
          g STATUS INBOX (MESSAGES UNSEEN)\r\n\
          h EXAMINE INBOX\r\n\
          i UID SEARCH ALL\r\n",
    )
    .await;
    assert!(out.contains("UID 1 FLAGS (\\Deleted \\Seen)"), "{out}");
    assert!(out.contains("* SEARCH 2\r\ne OK"), "{out}");
    assert!(out.contains("(MESSAGES 1 UNSEEN 0)"), "{out}");
    assert!(out.contains("* SEARCH 1\r\ni OK"), "{out}");
}

#[tokio::test]
async fn close_respects_shared_expunge_right_and_owner() {
    let fix = shared_copy_fixture();
    let bob = run_session(
        Arc::clone(&fix),
        b"a LOGIN bob@example.com p\r\n\
          b SELECT INBOX\r\n\
          c UID STORE 1 +FLAGS (\\Deleted)\r\n\
          d UID COPY 1 Archive\r\n\
          e SELECT Projects\r\n\
          f UID STORE 1 +FLAGS (\\Deleted)\r\n\
          g LOGOUT\r\n",
    )
    .await;
    assert!(bob.contains("f OK UID STORE completed"), "{bob}");
    // Archive allows inserts (READ-WRITE) but lacks e. Projects allows expunge.
    let out = run_session(
        fix,
        b"a LOGIN alice@example.com p\r\n\
          b SELECT #user/bob@example.com/INBOX\r\nc CLOSE\r\n\
          d SELECT #user/bob@example.com/Archive\r\ne CLOSE\r\n\
          f SELECT #user/bob@example.com/Projects\r\ng CLOSE\r\n\
          h STATUS #user/bob@example.com/INBOX (MESSAGES)\r\n\
          i STATUS #user/bob@example.com/Archive (MESSAGES)\r\n\
          j STATUS #user/bob@example.com/Projects (MESSAGES)\r\n\
          k STATUS INBOX (HIGHESTMODSEQ)\r\n",
    )
    .await;
    assert_eq!(out.matches("OK CLOSE completed").count(), 3, "{out}");
    assert!(out.contains("/INBOX\" (MESSAGES 1)"), "{out}");
    assert!(out.contains("/Archive\" (MESSAGES 1)"), "{out}");
    assert!(out.contains("/Projects\" (MESSAGES 0)"), "{out}");
    assert!(out.contains("\"INBOX\" (HIGHESTMODSEQ 1)"), "{out}");
}

/// `UID EXPUNGE` removes only `\Deleted`-flagged emails. The
/// canonical writeback flow is `STORE +FLAGS (\Deleted)` then
/// `UID EXPUNGE`. The expunged messages emit `* <seq> EXPUNGE` and
/// disappear from subsequent fetches.
#[tokio::test]
async fn uid_expunge_drops_only_deleted_flagged_messages() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID STORE 1 +FLAGS (\\Deleted)\r\n\
        d UID EXPUNGE 1:*\r\n\
        e UID FETCH 1:* (UID)\r\n\
        f LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    // Only the \Deleted-flagged UID 1 expunges; UID 2 (only
    // \Flagged in imap-small.toml) survives.
    assert!(out.contains("* 1 EXPUNGE"), "got: {out:?}");
    assert!(!out.contains("* 2 EXPUNGE"));
    assert!(out.contains("d OK UID EXPUNGE completed"));
    // Post-expunge: UID 1 is retired but UID 2 keeps its UID per
    // RFC 3501 §2.3.1.1 (UIDs must never be reused). The surviving
    // message takes sequence number 1 (only live message in the
    // mailbox) but its UID stays 2.
    let post = out
        .split("d OK UID EXPUNGE completed")
        .nth(1)
        .expect("post-expunge");
    assert!(
        post.contains("* 1 FETCH (UID 2)"),
        "surviving message missing post-expunge or UID was reassigned: {post:?}"
    );
    assert!(
        !post.contains("UID 1)"),
        "UID 1 should not have been reused: {post:?}"
    );
}

#[tokio::test]
async fn body_raw_bytes_emits_verbatim_through_imap_fetch() {
    // Adversarial-shape fixture: the email's raw bytes deliberately
    // claim a multipart/mixed Content-Type but never emit the
    // boundary, so a strict client will fail to parse. The IMAP
    // mock must hand the bytes back verbatim - that's the whole
    // point of the body_raw_bytes escape hatch.
    let scenario = r#"
        fixture({ name = "raw" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "ignored",
            body_raw_bytes = "From: alice@example.com\r\nSubject: malformed\r\nContent-Type: multipart/mixed; boundary=\"X\"\r\n\r\n--X-but-no-real-boundary\r\nbroken body\r\n",
        })
    "#;
    let imap_script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 1 (UID RFC822.SIZE BODY.PEEK[])\r\n\
        d UID FETCH 1 (BODY.PEEK[HEADER])\r\n\
        e UID FETCH 1 (BODY.PEEK[TEXT])\r\n\
        f UID FETCH 1 (BODYSTRUCTURE)\r\n\
        q LOGOUT\r\n";
    let out = run_with_lua_scenario(scenario, imap_script).await;

    let raw = "From: alice@example.com\r\nSubject: malformed\r\nContent-Type: multipart/mixed; boundary=\"X\"\r\n\r\n--X-but-no-real-boundary\r\nbroken body\r\n";

    // BODY[] = raw bytes verbatim, RFC822.SIZE = byte length.
    assert!(out.contains(raw), "BODY[] not verbatim: {out:?}");
    assert!(
        out.contains(&format!("RFC822.SIZE {}", raw.len())),
        "RFC822.SIZE wrong: {out:?}"
    );
    assert!(out.contains("c OK UID FETCH completed"));

    // BODY[HEADER] = headers through the blank separator line, which
    // RFC 9051 section 6.4.5 includes in every header fetch.
    let head = &raw[..raw.find("\r\n\r\n").unwrap() + 4];
    assert!(
        out.contains(&format!("BODY[HEADER] {{{}}}\r\n{head}", head.len())),
        "BODY[HEADER] slice wrong: {out:?}"
    );
    assert!(out.contains("d OK UID FETCH completed"));

    // BODY[TEXT] = bytes after CRLFCRLF.
    let text = &raw[raw.find("\r\n\r\n").unwrap() + 4..];
    assert!(
        out.contains(&format!("BODY[TEXT] {{{}}}\r\n{text}", text.len())),
        "BODY[TEXT] slice wrong: {out:?}"
    );
    assert!(out.contains("e OK UID FETCH completed"));

    // BODYSTRUCTURE returns a single text/plain leaf reporting the
    // raw octet count. Lossy by design (the bytes claim multipart);
    // this is the documented best-effort answer for raw-bytes emails.
    assert!(
        out.contains(&format!(
            "BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"8BIT\" {} ",
            raw.len()
        )),
        "BODYSTRUCTURE missing raw-leaf shape: {out:?}"
    );
    assert!(out.contains("f OK UID FETCH completed"));
}

/// Regression for the IMAP UID stability contract (RFC 3501
/// §2.3.1.1): once a UID is assigned to a message in a mailbox, it
/// must never refer to a different message. Pre-fix the wire
/// derived UIDs from filter-then-enumerate over the live email
/// list, so deleting UID 1 silently shifted UID 2 down to UID 1 -
/// cached UID 1 would now identify a different message under the same
/// UIDVALIDITY.
#[tokio::test]
async fn uid_expunge_does_not_reuse_uid_after_delete() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID STORE 1 +FLAGS (\\Deleted)\r\n\
        d UID EXPUNGE 1\r\n\
        e UID FETCH 1:* (UID)\r\n\
        f STATUS \"INBOX\" (UIDNEXT)\r\n\
        g LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("d OK UID EXPUNGE completed"));

    // After expunging UID 1, the surviving message (UID 2) keeps
    // UID 2; the addressable UID-1 slot is gone forever. The
    // sequence number is 1 (only live message) but the UID stays.
    let post_e = out.split("e OK").next().expect("transcript before e OK");
    assert!(
        post_e.contains("* 1 FETCH (UID 2)"),
        "UID was reused after expunge: {post_e:?}"
    );

    // UIDNEXT keeps growing across the delete; it never drops back
    // to the freed value. Pre-fix UIDNEXT was `exists + 1` so a
    // 2-msg mailbox showed UIDNEXT=3, then after expunging one it
    // would have shrunk to UIDNEXT=2.
    assert!(
        out.contains("UIDNEXT 3"),
        "UIDNEXT shrank after expunge: {out:?}"
    );
}

/// Regression for the cross-mailbox UID stability contract: COPY
/// allocates a fresh UID in the target mailbox; subsequent EXPUNGE
/// in the source must not affect the target's UID. Pre-fix any
/// mutation reshuffled enumeration in BOTH mailboxes.
#[tokio::test]
async fn uid_copy_then_source_expunge_keeps_target_uid_stable() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID COPY 1 \"Archive\"\r\n\
        d UID STORE 1 +FLAGS (\\Deleted)\r\n\
        e UID EXPUNGE 1\r\n\
        f SELECT \"Archive\"\r\n\
        g UID FETCH 1:* (UID)\r\n\
        h STATUS \"Archive\" (UIDNEXT)\r\n\
        i LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(
        out.contains("c OK [COPYUID 1 1 1] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(out.contains("e OK UID EXPUNGE completed"));

    // Archive sees the copied email at UID 1 (its first allocation
    // in that mailbox), and that UID survives the source-side
    // expunge.
    let post_g = out.split("g OK").next().expect("transcript before g OK");
    assert!(
        post_g.contains("* 1 FETCH (UID 1)"),
        "Archive UID changed after source expunge: {post_g:?}"
    );

    // Archive's UIDNEXT = 2 (one message ever assigned a UID in
    // Archive). Pre-fix it would have stayed flat across
    // source-mailbox mutations or reflected source-mailbox state.
    assert!(
        out.contains("Archive\" (UIDNEXT 2)"),
        "Archive UIDNEXT off: {out:?}"
    );
}

/// `UID EXPUNGE` is a no-op when no message in range carries
/// `\Deleted`: the tagged OK fires but no `* <seq> EXPUNGE` lines
/// are emitted and the mailbox view is unchanged.
#[tokio::test]
async fn uid_expunge_without_deleted_flag_is_noop() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID EXPUNGE 1:*\r\n\
        d UID FETCH 1:* (UID)\r\n\
        e LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    let pre_post_split: Vec<&str> = out.split("c OK UID EXPUNGE completed").collect();
    assert_eq!(pre_post_split.len(), 2, "tagged OK missing: {out:?}");
    let pre = pre_post_split[0];
    assert!(!pre.contains("EXPUNGE\r\n"), "stray EXPUNGE: {pre:?}");
    let post = pre_post_split[1];
    assert!(post.contains("* 1 FETCH (UID 1)"));
    assert!(post.contains("* 2 FETCH (UID 2)"));
}

// ── CONDSTORE / QRESYNC (RFC 7162) ─────────────────────────────────

/// A client opens folders with `SELECT INBOX (CONDSTORE)` (RFC 7162
/// 3.1.1). The mock must accept the select-parameter group instead of
/// rejecting the trailing parens as junk (replying BAD). QRESYNC's
/// `(QRESYNC (<uidvalidity> <modseq>))` form is accepted too, but only
/// once the connection has ENABLEd QRESYNC (RFC 7162 3.2.3): before
/// that it is `BAD`, and the refusal does not enable it.
#[tokio::test]
async fn select_accepts_condstore_and_qresync_select_parameters() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\" (CONDSTORE)\r\n\
        b2 EXAMINE \"INBOX\" (QRESYNC (1 1))\r\n\
        b3 EXAMINE \"INBOX\" (QRESYNC (1 1))\r\n\
        b4 ENABLE QRESYNC\r\n\
        c EXAMINE \"INBOX\" (QRESYNC (1 1))\r\n\
        d LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(
        out.contains("b OK [READ-WRITE] SELECT completed"),
        "got: {out}"
    );
    assert!(
        out.contains("b2 BAD QRESYNC parameter requires ENABLE QRESYNC"),
        "got: {out}"
    );
    assert!(
        out.contains("b3 BAD QRESYNC parameter requires ENABLE QRESYNC"),
        "a refused QRESYNC parameter must not enable QRESYNC: {out}"
    );
    assert!(
        out.contains("c OK [READ-ONLY] EXAMINE completed"),
        "got: {out}"
    );
    // A baseline (never-mutated) fixture reports HIGHESTMODSEQ 1.
    assert!(out.contains("* OK [HIGHESTMODSEQ 1] modseq"), "got: {out}");
    // No expunges on a fresh fixture: QRESYNC emits no VANISHED.
    assert!(!out.contains("VANISHED"), "unexpected VANISHED: {out}");
}

/// The real CONDSTORE delta path the cut exists to prove: a flag write
/// advances the account modseq, so a follow-up `FETCH (CHANGEDSINCE
/// <old>)` returns only the mutated message (carrying its new MODSEQ),
/// and SELECT reports the advanced HIGHESTMODSEQ.
#[tokio::test]
async fn condstore_changedsince_returns_only_mutated_message() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\" (CONDSTORE)\r\n\
        c UID STORE 2 +FLAGS (\\Answered)\r\n\
        d SELECT \"INBOX\" (CONDSTORE)\r\n\
        e UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 1)\r\n\
        f LOGOUT\r\n";
    let out = run_with_imap_small(script).await;

    // Before the write, HIGHESTMODSEQ is the baseline 1. After the
    // write bumps the account counter, the re-SELECT reports 2.
    let post_store = out
        .split("c OK UID STORE completed")
        .nth(1)
        .expect("post-store");
    assert!(
        post_store.contains("* OK [HIGHESTMODSEQ 2] modseq"),
        "highestmodseq did not advance: {out}"
    );

    // CHANGEDSINCE 1 returns ONLY uid 2 (modseq 2 > 1); uid 1 is
    // untouched (modseq 1, not > 1) and is filtered out.
    let delta = out
        .split("d OK [READ-WRITE] SELECT completed")
        .nth(1)
        .expect("post-reselect");
    let delta = delta
        .split("e OK UID FETCH completed")
        .next()
        .expect("delta window");
    assert!(delta.contains("UID 2"), "mutated message missing: {delta}");
    assert!(
        delta.contains("MODSEQ (2)"),
        "advanced modseq missing: {delta}"
    );
    assert!(
        !delta.contains("UID 1 "),
        "untouched message leaked into delta: {delta}"
    );
    assert!(
        !delta.contains("* 1 FETCH"),
        "untouched message leaked into delta: {delta}"
    );
}

/// QRESYNC expunge-delta: after a message is expunged its UID-history
/// slot retires to `None`. Re-opening with `SELECT (QRESYNC (... <known
/// uids>))` reports it via `* VANISHED (EARLIER) <uid>`, bounded to the
/// client's known-UID set.
#[tokio::test]
async fn qresync_select_emits_vanished_for_expunged_uid() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID STORE 1 +FLAGS (\\Deleted)\r\n\
        d UID EXPUNGE 1\r\n\
        e0 ENABLE QRESYNC\r\n\
        e SELECT \"INBOX\" (QRESYNC (1 1 1:2))\r\n\
        f LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(
        out.contains("d OK UID EXPUNGE completed"),
        "expunge failed: {out}"
    );
    let reopen = out
        .split("d OK UID EXPUNGE completed")
        .nth(1)
        .expect("post-expunge");
    assert!(
        reopen.contains("* VANISHED (EARLIER) 1\r\n"),
        "VANISHED missing for expunged uid: {reopen}"
    );
}

/// RFC 7162 3.2.5.1: a QRESYNC SELECT reports every message whose modseq
/// exceeds the supplied modseq with `FETCH (UID FLAGS MODSEQ)` after any
/// VANISHED (EARLIER), bounded to the known-UID set when one is given,
/// and nothing for a UIDVALIDITY that is not the mailbox's. The second
/// SELECT on the connection implicitly closes the first, announced with
/// `OK [CLOSED]` (RFC 7162 3.2.11).
#[tokio::test]
async fn qresync_select_reports_messages_changed_since_the_client_modseq() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID STORE 2 +FLAGS (\\Answered)\r\n\
        d ENABLE QRESYNC\r\n\
        e SELECT \"INBOX\" (QRESYNC (1 1 1:2))\r\n\
        f SELECT \"INBOX\" (QRESYNC (1 1 1))\r\n\
        g SELECT \"INBOX\" (QRESYNC (9 1))\r\n\
        h LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    let section = |from: &str, to: &str| -> String {
        let after = out.split(from).nth(1).expect(from);
        after.split(to).next().expect(to).to_string()
    };
    let e = section("d OK ENABLE completed", "e OK");
    assert!(
        e.starts_with("\r\n* OK [CLOSED]"),
        "implicit close announced first: {e}"
    );
    assert!(
        e.contains("* 2 FETCH (UID 2 FLAGS (")
            && e.contains("\\Answered")
            && e.contains("MODSEQ (2))"),
        "changed UID 2 reported: {e}"
    );
    assert!(!e.contains("UID 1 FLAGS"), "unchanged UID 1 is not: {e}");
    let f = section("e OK", "f OK");
    assert!(!f.contains("FETCH"), "UID 2 outside the known set: {f}");
    let g = section("f OK", "g OK");
    assert!(!g.contains("FETCH"), "another UIDVALIDITY is ignored: {g}");
}

/// Client-sent synchronizing literals (RFC 3501 4.3) frame by octet
/// count: the server answers `+` and the payload's spaces, quotes and
/// parens are data. An astring argument (LOGIN, SELECT) and a SEARCH
/// operand both accept one. A literal larger than the command budget is
/// refused before `+`, and LITERAL+ (not advertised) is consumed and
/// refused, leaving the next command in step.
#[tokio::test]
async fn client_literals_are_read_by_octet_count() {
    let script = b"\
        a LOGIN {1}\r\nu {1}\r\np\r\n\
        b SELECT {5}\r\nINBOX\r\n\
        c UID SEARCH SUBJECT {5}\r\nre: H\r\n\
        d UID SEARCH SUBJECT {3}\r\n\"( \r\n\
        e UID SEARCH SUBJECT {99999999}\r\n\
        f UID SEARCH SUBJECT {2+}\r\nre\r\n\
        g NOOP\r\n\
        h LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("+ Ready for literal data\r\n"), "{out}");
    assert!(out.contains("a OK"), "LOGIN via literals: {out}");
    assert!(
        out.contains("b OK [READ-WRITE] SELECT"),
        "SELECT via literal: {out}"
    );
    assert!(
        out.contains("* SEARCH 2\r\nc OK"),
        "SEARCH literal operand: {out}"
    );
    assert!(
        out.contains("* SEARCH\r\nd OK"),
        "payload syntax is data: {out}"
    );
    assert!(out.contains("e BAD literal too large"), "{out}");
    assert!(out.contains("f BAD LITERAL+ is not advertised"), "{out}");
    assert!(out.contains("g OK"), "stream stays in step: {out}");
}

#[tokio::test]
async fn literal_plus_frames_text_and_append_octets() {
    let script = b"\
        a CAPABILITY\r\n\
        b LOGIN {1+}\r\nu {0+}\r\n\r\n\
        c APPEND {4+}\r\nSent {18+}\r\nSubject: x\r\n\r\n\xffabc\r\n\
        d SELECT {4+}\r\nSent\r\n\
        e UID SEARCH SUBJECT {1+}\r\nx\r\n\
        f UID FETCH 1 BODY[HEADER.FIELDS ({7+}\r\nSubject)]\r\n\
        g UID FETCH 1 BODY[TEXT]<1.3>\r\n\
        h APPEND INBOX {26214401+}\r\n";
    let out = run_with_fixture_path("fixtures/altibox.toml", script).await;
    for prefix in ["* CAPABILITY ", "b OK [CAPABILITY "] {
        assert!(
            out.lines().any(|line| {
                line.starts_with(prefix) && line.split_ascii_whitespace().any(|t| t == "LITERAL+")
            }),
            "{out}"
        );
    }
    assert!(out.contains("c OK [APPENDUID "), "{out}");
    assert!(out.contains("d OK [READ-WRITE] SELECT"), "{out}");
    assert!(out.contains("* SEARCH 1\r\ne OK"), "{out}");
    assert!(out.contains("Subject: x\r\n\r\n)\r\nf OK"), "{out}");
    assert!(out.contains("BODY[TEXT]<1> {3}\r\nabc)\r\ng OK"), "{out}");
    assert!(
        out.ends_with("* BYE [TOOBIG] APPEND message too large\r\n"),
        "{out}"
    );
    assert!(!out.contains("+ Ready for literal data"), "{out}");
}

#[tokio::test]
async fn literal_minus_checks_each_literal_and_preserves_pipelining() {
    let mut fix = fixture::load(std::path::Path::new("fixtures/imap-small.toml")).unwrap();
    fix.imap.authenticated_capabilities = Some(vec!["IMAP4rev1".into(), "LITERAL-".into()]);
    let mut script = b"a LOGIN {1+}\r\nu pw\r\nb LOGIN u pw\r\nc SELECT INBOX\r\n".to_vec();
    for (tag, command, size, suffix) in [
        ("d", "UID SEARCH SUBJECT", 4096, "+"),
        ("e", "UID SEARCH SUBJECT", 4097, "+"),
        ("f", "APPEND INBOX", 4097, "+"),
        ("g", "APPEND INBOX", 4097, ""),
    ] {
        script.extend_from_slice(format!("{tag} {command} {{{size}{suffix}}}\r\n").as_bytes());
        let headers = b"Subject: boundary\r\n\r\n";
        script.extend_from_slice(headers);
        script.resize(script.len() + size - headers.len(), b'x');
        script.extend_from_slice(b"\r\n");
    }
    script.extend_from_slice(b"h NOOP\r\ni LOGOUT\r\n");
    let out = run_with_loaded_fixture(fix, &script).await;
    assert!(out.contains("a BAD LITERAL+ is not advertised"), "{out}");
    assert!(
        out.contains("b OK [CAPABILITY IMAP4rev1 LITERAL-]"),
        "{out}"
    );
    assert!(out.contains("d OK"), "{out}");
    assert!(out.contains("e BAD LITERAL- exceeds 4096 octets"), "{out}");
    assert!(
        out.contains("f BAD [TOOBIG] LITERAL- exceeds 4096 octets"),
        "{out}"
    );
    assert!(out.contains("g OK [APPENDUID "), "{out}");
    assert!(out.contains("h OK"), "{out}");
    assert_eq!(out.matches("+ Ready for literal data").count(), 1, "{out}");
}

/// Command bytes that are not UTF-8 are a tagged BAD after the command is
/// framed, not a dropped connection.
#[tokio::test]
async fn non_utf8_command_is_a_tagged_bad() {
    let script =
        b"a LOGIN \"u\" \"p\"\r\nb NOOP \xff\r\nc SELECT {2}\r\n\xff\xfe\r\nd NOOP\r\ne LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("b BAD command is not valid UTF-8"), "{out}");
    assert!(out.contains("c BAD literal is not valid UTF-8"), "{out}");
    assert!(out.contains("d OK"), "stream stays in step: {out}");
}

/// Core UID SEARCH keys and grouped conditions against the
/// imap-small pair (UID 1: alice, "Hello", \Seen, sent 09:59:50Z;
/// UID 2: carol, "Re: Hello", \Flagged, sent 10:59:55Z, both
/// 15-Jan-2026). Each line pins which UIDs match.
#[tokio::test]
async fn uid_search_serves_core_keys_and_grouped_conditions() {
    let cases: &[(&str, &str)] = &[
        ("FROM \"ALICE\"", "* SEARCH 1"),
        ("TO \"bob@example.com\"", "* SEARCH 1 2"),
        (
            r#"OR (TO "bob@example.com") (OR (CC "bob@example.com") (BCC "bob@example.com"))"#,
            "* SEARCH 1 2",
        ),
        ("SUBJECT \"re:\"", "* SEARCH 2"),
        ("BODY \"reply\"", "* SEARCH 2"),
        ("BODY \"Hello\"", "* SEARCH"),
        ("TEXT \"Hello\"", "* SEARCH 1 2"),
        ("HEADER In-Reply-To \"\"", "* SEARCH 2"),
        ("NOT ((FROM \"alice\"))", "* SEARCH 2"),
        (
            "OR (OR (FROM \"alice\") (FROM \"nobody\")) (SUBJECT \"zzz\")",
            "* SEARCH 1",
        ),
        ("SEEN", "* SEARCH 1"),
        ("UNSEEN FLAGGED", "* SEARCH 2"),
        ("KEYWORD $Important", "* SEARCH"),
        (
            "SENTSINCE 15-Jan-2026 SENTBEFORE 16-Jan-2026",
            "* SEARCH 1 2",
        ),
        ("SENTON 14-Jan-2026", "* SEARCH"),
        ("ON 15-Jan-2026", "* SEARCH 1 2"),
        ("BEFORE 15-Jan-2026", "* SEARCH"),
        ("SMALLER 1", "* SEARCH"),
        ("LARGER 1", "* SEARCH 1 2"),
        ("NEW", "* SEARCH"),
        ("DELETED", "* SEARCH"),
        ("UID 2,99", "* SEARCH 2"),
        ("CHARSET UTF-8 OLD", "* SEARCH 1 2"),
    ];
    let mut script = String::from("a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\n");
    for (i, (criteria, _)) in cases.iter().enumerate() {
        script.push_str(&format!("s{i} UID SEARCH {criteria}\r\n"));
    }
    script.push_str("x1 UID SEARCH CHARSET KOI8-R ALL\r\nx2 UID SEARCH\r\nz LOGOUT\r\n");
    let out = run_with_imap_small(script.as_bytes()).await;
    for (i, (criteria, want)) in cases.iter().enumerate() {
        let before = out
            .split(&format!("s{i} OK UID SEARCH completed"))
            .next()
            .unwrap_or_else(|| panic!("{criteria}: {out}"));
        let got = before.rsplit("\r\n* SEARCH").next().unwrap_or("");
        assert_eq!(
            format!("* SEARCH{}", got.trim_end_matches("\r\n")),
            *want,
            "{criteria}: {out}"
        );
    }
    assert!(out.contains("x1 NO [BADCHARSET (US-ASCII UTF-8)]"), "{out}");
    assert!(out.contains("x2 BAD"), "{out}");
}

// ── Multi-account (Stage 4: AUTH-driven account binding) ────────────

async fn run_with_multi_account(script: &[u8], store: saehrimnir::oauth::TokenStore) -> String {
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap(),
    );
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(
            server,
            imap::Handles {
                token_store: store,
                ..imap::Handles::new(fix)
            },
            &mut rx,
        )
        .await
    });
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

#[tokio::test]
async fn imap_login_binds_to_matching_account_and_lists_its_mailboxes() {
    // LOGIN with secondary's email -> LIST returns only secondary's
    // mailbox. The primary account's mailbox is invisible.
    let script = b"\
        a1 LOGIN \"secondary@example.com\" \"password\"\r\n\
        a2 LIST \"\" \"*\"\r\n\
        a3 LOGOUT\r\n";
    let out = run_with_multi_account(script, saehrimnir::oauth::TokenStore::default()).await;
    let lists: Vec<&str> = out
        .split("\r\n")
        .filter(|l| l.starts_with("* LIST"))
        .collect();
    assert_eq!(lists.len(), 1);
    assert!(
        lists[0].contains("INBOX") && !lists[0].contains("mbx-primary-inbox"),
        "expected secondary's inbox; got {lists:?}",
    );
}

#[tokio::test]
async fn imap_login_unrecognised_user_stays_on_primary() {
    // No matching account -> connection stays on primary, matching
    // the v0 no-auth baseline.
    let script = b"\
        a1 LOGIN \"nobody@example.com\" \"password\"\r\n\
        a2 STATUS INBOX (MESSAGES)\r\n\
        a3 LOGOUT\r\n";
    let out = run_with_multi_account(script, saehrimnir::oauth::TokenStore::default()).await;
    // Primary has email-primary-001 in its inbox.
    assert!(out.contains("* STATUS \"INBOX\" (MESSAGES 1)"), "got {out}");
}

#[tokio::test]
async fn imap_authenticate_xoauth2_resolves_via_token_store() {
    let store = saehrimnir::oauth::TokenStore::default();
    let token = store.mint("authorization_code", "account-secondary");
    // The `user=` field names the PRIMARY account while the bearer was
    // minted for the secondary, so only a bearer-first binding reads
    // the secondary's mail: the `user=` fallback would bind primary,
    // and no binding at all would stay on primary. Both accounts have
    // one INBOX message, so LIST or a count cannot tell them apart;
    // the subject can.
    let payload = format!("user=primary@example.com\x01auth=Bearer {token}\x01\x01");
    let encoded = base64_encode(payload.as_bytes());
    let script = format!(
        "a1 AUTHENTICATE XOAUTH2 {encoded}\r\n\
         a2 SELECT INBOX\r\n\
         a3 UID FETCH 1:* (ENVELOPE)\r\n\
         a4 LOGOUT\r\n"
    );
    let out = run_with_multi_account(script.as_bytes(), store).await;
    assert!(out.contains("a3 OK"), "{out}");
    assert!(out.contains("Hello secondary"), "{out}");
    assert!(!out.contains("Hello primary"), "{out}");
}

/// A live token minted for an account the fixture does not declare is
/// no bearer match: the `user=` field binds instead, exactly as for an
/// unknown token, rather than the session binding to an account that
/// owns nothing.
#[tokio::test]
async fn imap_authenticate_xoauth2_ignores_token_for_undeclared_account() {
    let store = saehrimnir::oauth::TokenStore::default();
    let token = store.mint("authorization_code", "account-undeclared");
    let payload = format!("user=secondary@example.com\x01auth=Bearer {token}\x01\x01");
    let encoded = base64_encode(payload.as_bytes());
    let script = format!(
        "a1 AUTHENTICATE XOAUTH2 {encoded}\r\n\
         a2 SELECT INBOX\r\n\
         a3 UID FETCH 1:* (ENVELOPE)\r\n\
         a4 LOGOUT\r\n"
    );
    let out = run_with_multi_account(script.as_bytes(), store).await;
    assert!(out.contains("a3 OK"), "{out}");
    assert!(out.contains("Hello secondary"), "{out}");
}

/// The `user=` fallback on its own: with no bearer the store knows,
/// `user=` decides the binding.
#[tokio::test]
async fn imap_authenticate_xoauth2_falls_back_to_user_field() {
    let payload = "user=secondary@example.com\x01auth=Bearer unknown\x01\x01";
    let encoded = base64_encode(payload.as_bytes());
    let script = format!(
        "a1 AUTHENTICATE XOAUTH2 {encoded}\r\n\
         a2 SELECT INBOX\r\n\
         a3 UID FETCH 1:* (ENVELOPE)\r\n\
         a4 LOGOUT\r\n"
    );
    let out =
        run_with_multi_account(script.as_bytes(), saehrimnir::oauth::TokenStore::default()).await;
    assert!(out.contains("Hello secondary"), "{out}");
    assert!(!out.contains("Hello primary"), "{out}");
}

/// Two TCP connections against the same shared `RequestLog` each
/// get a distinct `connection_id`, and every command on a given
/// connection carries the same id. The Phase 7 ratatoskr harness
/// assertion ("one LOGIN + one SELECT per (account, folder) batch")
/// is derived directly from this primitive.
#[tokio::test]
async fn per_connection_id_groups_request_log_entries() {
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap(),
    );
    let shared_log = saehrimnir::request_log::RequestLog::default();

    async fn drive_session(
        fix: saehrimnir::shared::FixtureHandle,
        log: saehrimnir::request_log::RequestLog,
        script: &[u8],
    ) {
        let (server, mut client) = tokio::io::duplex(32 * 1024);
        let (_tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut rx = rx;
            imap::serve_connection(
                server,
                imap::Handles {
                    request_log: log,
                    ..imap::Handles::new(fix)
                },
                &mut rx,
            )
            .await
        });
        client.write_all(script).await.unwrap();
        client.shutdown().await.unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        task.await.unwrap().unwrap();
    }

    drive_session(
        Arc::clone(&fix),
        shared_log.clone(),
        b"a LOGIN u p\r\nb SELECT INBOX\r\nc UID FETCH 1 (UID)\r\nq LOGOUT\r\n",
    )
    .await;
    drive_session(
        Arc::clone(&fix),
        shared_log.clone(),
        b"a LOGIN u p\r\nb SELECT INBOX\r\nq LOGOUT\r\n",
    )
    .await;

    let entries: Vec<_> = shared_log
        .snapshot()
        .into_iter()
        .filter(|e| e.protocol == "imap")
        .collect();
    let ids: Vec<u64> = entries.iter().filter_map(|e| e.connection_id).collect();
    assert_eq!(ids.len(), entries.len(), "every imap entry has an id");
    let mut distinct: Vec<u64> = ids.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), 2, "two TCP connections, two ids: {ids:?}");

    // First session: 4 commands (LOGIN, SELECT, UID FETCH, LOGOUT).
    // Second session: 3 (LOGIN, SELECT, LOGOUT). Verify the run
    // lengths match by walking the log in order.
    let first_id = ids[0];
    let first_run = ids.iter().take_while(|&&i| i == first_id).count();
    let second_run = ids.iter().skip(first_run).count();
    assert_eq!(first_run, 4);
    assert_eq!(second_run, 3);
    let second_id = ids[first_run];
    assert!(ids[first_run..].iter().all(|&i| i == second_id));
}

fn base64_encode(bytes: &[u8]) -> String {
    // Standard base64 with `=` padding.
    const ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(ALPHA[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHA[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() >= 2 {
            out.push(ALPHA[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() == 3 {
            out.push(ALPHA[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// IMAP container CRUD over a single
/// connection drives CREATE -> LIST -> RENAME -> LIST -> DELETE -> LIST,
/// and each `LIST` block must reflect the preceding mutation, since the
/// gate's `containers_list` is exactly a follow-up mailbox `LIST`.
#[tokio::test]
async fn create_rename_delete_round_trips_through_list() {
    let script = b"\
        a1 LOGIN \"alice\" \"hunter2\"\r\n\
        c1 CREATE \"HarnessBox\"\r\n\
        l1 LIST \"\" \"*\"\r\n\
        r1 RENAME \"HarnessBox\" \"HarnessBoxRenamed\"\r\n\
        l2 LIST \"\" \"*\"\r\n\
        d1 DELETE \"HarnessBoxRenamed\"\r\n\
        l3 LIST \"\" \"*\"\r\n\
        a9 LOGOUT\r\n";
    let out = run_with_fixture(script).await;

    assert!(
        out.contains("c1 OK CREATE completed"),
        "create failed: {out}"
    );
    assert!(
        out.contains("r1 OK RENAME completed"),
        "rename failed: {out}"
    );
    assert!(
        out.contains("d1 OK DELETE completed"),
        "delete failed: {out}"
    );

    // Slice the transcript into the three LIST blocks by their tagged
    // completions (untagged `* LIST` lines precede each tag).
    let i1 = out.find("l1 OK LIST").expect("l1");
    let i2 = out.find("l2 OK LIST").expect("l2");
    let i3 = out.find("l3 OK LIST").expect("l3");
    let after_create = &out[..i1];
    let after_rename = &out[i1..i2];
    let after_delete = &out[i2..i3];

    // CREATE is reflected.
    assert!(
        after_create.contains("\"HarnessBox\"\r\n"),
        "created mailbox missing from LIST: {after_create}"
    );
    // RENAME is reflected: new name present, old name gone.
    assert!(
        after_rename.contains("\"HarnessBoxRenamed\"\r\n"),
        "renamed mailbox missing from LIST: {after_rename}"
    );
    assert!(
        !after_rename.contains("\"HarnessBox\"\r\n"),
        "old mailbox name still listed after rename: {after_rename}"
    );
    // DELETE is reflected: neither name present.
    assert!(
        !after_delete.contains("HarnessBox"),
        "deleted mailbox still listed: {after_delete}"
    );
}

#[tokio::test]
async fn rename_refuses_to_reparent_a_mailbox_under_itself_or_its_child() {
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/mailbox-delete.toml")).unwrap(),
    );
    let before = fix.read().unwrap().primary_state().to_string();
    let out = run_session(
        Arc::clone(&fix),
        b"\
        a1 LOGIN \"test@example.com\" \"p\"\r\n\
        a2 LIST \"\" \"*\"\r\n\
        a3 RENAME Work Work/New\r\n\
        a4 RENAME Work Work/Sub/New\r\n\
        a5 LIST \"\" \"*\"\r\n\
        a6 LOGOUT\r\n",
    )
    .await;
    for expected in [
        "a3 NO RENAME target \"Work/New\" would leave a parent cycle",
        "a4 NO RENAME target \"Work/Sub/New\" would leave a parent cycle",
    ] {
        assert!(out.contains(expected), "missing {expected:?}: {out}");
    }
    let (first, second) = out.split_once("a2 OK LIST completed").unwrap();
    let list_rows = |part: &str| {
        part.lines()
            .filter(|line| line.starts_with("* LIST "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(list_rows(first), list_rows(second));
    assert_eq!(fix.read().unwrap().primary_state(), before);
}

#[tokio::test]
async fn rename_inbox_can_create_a_mailbox_under_an_inbox_child() {
    let script = b"\
        a1 LOGIN \"test@example.com\" \"p\"\r\n\
        a2 CREATE INBOX/Child\r\n\
        a3 RENAME INBOX INBOX/Child/OldInbox\r\n\
        a4 STATUS INBOX (MESSAGES)\r\n\
        a5 STATUS INBOX/Child/OldInbox (MESSAGES)\r\n\
        a6 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/mailbox-delete.toml", script).await;
    for expected in [
        "a2 OK CREATE completed",
        "a3 OK RENAME completed",
        "* STATUS \"INBOX\" (MESSAGES 0)",
        "* STATUS \"INBOX/Child/OldInbox\" (MESSAGES 2)",
    ] {
        assert!(out.contains(expected), "missing {expected:?}: {out}");
    }
}

#[tokio::test]
async fn rename_inbox_moves_messages_and_keeps_inbox_and_its_children() {
    let script = b"\
        a1 LOGIN \"test@example.com\" \"p\"\r\n\
        a2 CREATE \"INBOX/Child\"\r\n\
        a3 RENAME INBOX Work\r\n\
        a4 STATUS INBOX (MESSAGES UIDNEXT UIDVALIDITY)\r\n\
        a5 RENAME inbox Work/OldInbox\r\n\
        a6 LIST \"\" \"*\"\r\n\
        a7 STATUS INBOX (MESSAGES UIDNEXT UIDVALIDITY)\r\n\
        a8 STATUS Work (MESSAGES)\r\n\
        a9 STATUS Tag (MESSAGES)\r\n\
        a10 SELECT Work/OldInbox\r\n\
        a11 UID SEARCH ALL\r\n\
        a12 UID COPY 1 INBOX\r\n\
        a13 SELECT INBOX\r\n\
        a14 UID SEARCH ALL\r\n\
        a15 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/mailbox-delete.toml", script).await;
    for expected in [
        "a2 OK CREATE completed",
        "a3 NO RENAME target",
        "* STATUS \"INBOX\" (MESSAGES 2 UIDNEXT 3 UIDVALIDITY 1)",
        "a5 OK RENAME completed",
        "\"/\" \"INBOX/Child\"\r\n",
        "* STATUS \"INBOX\" (MESSAGES 0 UIDNEXT 3 UIDVALIDITY 1)",
        "* STATUS \"Work\" (MESSAGES 2)",
        "* STATUS \"Tag\" (MESSAGES 1)",
        "* SEARCH 1 2\r\na11 OK",
        "[COPYUID 1 1 3]",
        "* SEARCH 3\r\na14 OK",
    ] {
        assert!(out.contains(expected), "missing {expected:?}: {out}");
    }
}

/// IMAP RENAME doubles as a re-parent (a move under a new parent), the
/// path a client's folder move drives. Create a parent and a child
/// at top level, then RENAME the child to `Parent/Child` and assert the
/// follow-up LIST nests it under the parent.
#[tokio::test]
async fn rename_reparents_child_under_parent_in_list() {
    let script = b"\
        a1 LOGIN \"alice\" \"hunter2\"\r\n\
        c1 CREATE \"HParent\"\r\n\
        c2 CREATE \"HChild\"\r\n\
        r1 RENAME \"HChild\" \"HParent/HChild\"\r\n\
        l1 LIST \"\" \"*\"\r\n\
        a9 LOGOUT\r\n";
    let out = run_with_fixture(script).await;
    assert!(
        out.contains("r1 OK RENAME completed"),
        "reparent failed: {out}"
    );
    let i1 = out.find("l1 OK LIST").expect("l1");
    let after = &out[..i1];
    assert!(
        after.contains("\"HParent/HChild\"\r\n"),
        "child not reparented under parent in LIST: {after}"
    );
    assert!(
        !after.contains("\"HChild\"\r\n"),
        "child still listed at top level after reparent: {after}"
    );
}

#[tokio::test]
async fn malformed_login_leaves_the_connection_ready_for_retry() {
    let out = run_with_fixture(
        b"a LOGIN\r\n\
          b LOGIN alice\r\n\
          c LOGIN alice pw extra\r\n\
          d LOGIN alice \"unterminated\r\n\
          e LOGIN \"alice\"\"pw\"\r\n\
          f LOGIN {5}\r\nalicepw\r\n\
          g LOGIN alice p*w\r\n\
          h LOGIN alice \"bad\\escape\"\r\n\
          i SELECT INBOX\r\n\
          j LOGIN \"alice\" \"\"\r\n\
          k SELECT INBOX\r\n",
    )
    .await;
    for tag in ["a", "b", "c", "d", "e", "f", "g", "h"] {
        assert!(out.contains(&format!("\r\n{tag} BAD LOGIN")), "{out}");
    }
    assert!(
        out.contains("i BAD SELECT requires authentication"),
        "{out}"
    );
    assert!(out.contains("j OK [CAPABILITY"), "{out}");
    assert!(out.contains("k OK [READ-WRITE]"), "{out}");
}

#[tokio::test]
async fn malformed_plain_leaves_the_connection_ready_for_retry() {
    let mut script = b"a AUTHENTICATE PLAIN !!!\r\n\
                       b AUTHENTICATE PLAIN\r\nZ=g=\r\n\
                       c AUTHENTICATE PLAIN\r\n\xff\r\n\
                       d AUTHENTICATE PLAIN =\r\n\
                       e AUTHENTICATE PLAIN AHUA cA==\r\n\
                       f AUTHENTICATE PLAIN AHUAcA===\r\n"
        .to_vec();
    let invalid: &[&[u8]] = &[
        b"user",
        b"user\0pass",
        b"\0\0pass",
        b"\0user\0",
        b"\0user\0pass\0more",
        b"\0user\0\xff",
    ];
    for (i, data) in invalid.iter().enumerate() {
        let encoded = base64_encode(data);
        script.extend_from_slice(format!("p{i} AUTHENTICATE PLAIN {encoded}\r\n").as_bytes());
    }
    // Only the middle field selects the account. The authorization
    // identity and bearer-like text in the password both name primary.
    let store = saehrimnir::oauth::TokenStore::default();
    let token = store.mint("authorization_code", "account-primary");
    let payload = format!("primary@example.com\0secondary@example.com\0pw\x01auth=Bearer {token}");
    let valid = base64_encode(payload.as_bytes());
    let retry = format!(
        "g SELECT INBOX\r\nh AUTHENTICATE PLAIN\r\n{valid}\r\n\
         i SELECT INBOX\r\nj UID FETCH 1 (ENVELOPE)\r\n"
    );
    script.extend_from_slice(retry.as_bytes());
    let out = run_with_multi_account(&script, store).await;
    for tag in ["a", "b", "c", "d", "e", "f"] {
        assert!(
            out.contains(&format!("\r\n{tag} BAD AUTHENTICATE")),
            "{out}"
        );
    }
    for i in 0..invalid.len() {
        assert!(
            out.contains(&format!("p{i} BAD AUTHENTICATE PLAIN")),
            "{out}"
        );
    }
    assert!(
        out.contains("g BAD SELECT requires authentication"),
        "{out}"
    );
    assert!(out.contains("+\r\nh OK [CAPABILITY"), "{out}");
    assert!(out.contains("Hello secondary"), "{out}");
}

/// A LOGIN with an ordinary (non-sentinel) password still succeeds -
/// the opt-in rejection must NOT disturb the v0 accept-everything
/// baseline that the existing sync-harness scripts rely on.
#[tokio::test]
async fn login_with_ordinary_password_succeeds() {
    let script = b"\
        a1 LOGIN \"alice\" \"any-old-password\"\r\n\
        a2 SELECT \"INBOX\"\r\n\
        a3 LOGOUT\r\n";
    let out = run_with_fixture(script).await;
    assert!(
        out.contains("a1 OK [CAPABILITY"),
        "ordinary LOGIN should still succeed: {out}"
    );
    assert!(
        out.contains("a1 OK") && out.contains("LOGIN completed"),
        "ordinary LOGIN should still succeed: {out}"
    );
    // The connection reached the Authenticated state (SELECT worked).
    assert!(
        out.contains("a2 OK [READ-WRITE] SELECT completed"),
        "SELECT after ordinary LOGIN should work: {out}"
    );
}

/// A LOGIN presenting the reserved rejection sentinel password fails
/// with a tagged `NO [AUTHENTICATIONFAILED]`, and the connection stays
/// unauthenticated (a following SELECT is refused).
#[tokio::test]
async fn login_with_reject_sentinel_fails() {
    let script = b"\
        a1 LOGIN \"alice\" \"saehrimnir-reject-auth\"\r\n\
        a2 SELECT \"INBOX\"\r\n\
        a3 LOGOUT\r\n";
    let out = run_with_fixture(script).await;
    assert!(
        out.contains("a1 NO [AUTHENTICATIONFAILED]"),
        "reject sentinel should fail auth: {out}"
    );
    assert!(
        !out.contains("a1 OK"),
        "rejected LOGIN must not also report OK: {out}"
    );
    // Still not authenticated: SELECT before auth is a BAD.
    assert!(
        out.contains("a2 BAD"),
        "SELECT after a failed LOGIN should be refused: {out}"
    );
}

/// The same reserved sentinel, presented over `AUTHENTICATE PLAIN`
/// (`base64(\0user\0pass)`), also fails.
#[tokio::test]
async fn authenticate_plain_with_reject_sentinel_fails() {
    let payload = "\0alice\0saehrimnir-reject-auth";
    let encoded = base64_encode(payload.as_bytes());
    let script = format!(
        "a1 AUTHENTICATE PLAIN {encoded}\r\n\
         a2 SELECT \"INBOX\"\r\n\
         a3 LOGOUT\r\n"
    );
    let out = run_with_fixture(script.as_bytes()).await;
    assert!(
        out.contains("a1 NO [AUTHENTICATIONFAILED]"),
        "PLAIN reject sentinel should fail auth: {out}"
    );
    assert!(
        out.contains("a2 BAD"),
        "SELECT after a failed AUTHENTICATE should be refused: {out}"
    );
}

/// A `AUTHENTICATE PLAIN` with an ordinary password still authenticates
/// - the PLAIN rejection is opt-in on the sentinel only.
#[tokio::test]
async fn authenticate_plain_with_ordinary_password_succeeds() {
    let payload = "\0alice\0hunter2";
    let encoded = base64_encode(payload.as_bytes());
    let script = format!(
        "a1 AUTHENTICATE PLAIN {encoded}\r\n\
         a2 SELECT \"INBOX\"\r\n\
         a3 LOGOUT\r\n"
    );
    let out = run_with_fixture(script.as_bytes()).await;
    assert!(
        out.contains("a1 OK [CAPABILITY"),
        "ordinary PLAIN auth should succeed: {out}"
    );
    assert!(
        out.contains("a2 OK [READ-WRITE] SELECT completed"),
        "SELECT after ordinary PLAIN auth should work: {out}"
    );
}

/// `AUTHENTICATE LOGIN` is the two-step mechanism: `Username:` then
/// `Password:` prompts (base64), one answer each, and the username binds
/// the account. The secondary is named so a missing binding (which stays
/// on primary) cannot pass.
#[tokio::test]
async fn authenticate_login_two_step_binds_username() {
    let user = base64_encode(b"secondary@example.com");
    let pass = base64_encode(b"hunter2");
    let script = format!(
        "a1 AUTHENTICATE LOGIN\r\n\
         {user}\r\n\
         {pass}\r\n\
         a2 SELECT INBOX\r\n\
         a3 UID FETCH 1:* (ENVELOPE)\r\n\
         a4 LOGOUT\r\n"
    );
    let out =
        run_with_multi_account(script.as_bytes(), saehrimnir::oauth::TokenStore::default()).await;
    let prompts = out
        .find("+ VXNlcm5hbWU6\r\n")
        .zip(out.find("+ UGFzc3dvcmQ6\r\n"));
    assert!(
        matches!(prompts, Some((u, p)) if u < p),
        "expected Username: then Password: prompts: {out}"
    );
    assert!(out.contains("a1 OK [CAPABILITY"), "{out}");
    assert!(out.contains("Hello secondary"), "{out}");
    assert!(!out.contains("Hello primary"), "{out}");
}

/// Under SASL-IR the username rides the command line, so only the
/// password is prompted for.
#[tokio::test]
async fn authenticate_login_initial_response_prompts_only_password() {
    let user = base64_encode(b"alice");
    let pass = base64_encode(b"hunter2");
    let script = format!(
        "a1 AUTHENTICATE LOGIN {user}\r\n\
         {pass}\r\n\
         a2 SELECT \"INBOX\"\r\n\
         a3 LOGOUT\r\n"
    );
    let out = run_with_fixture(script.as_bytes()).await;
    assert!(!out.contains("+ VXNlcm5hbWU6"), "{out}");
    assert!(out.contains("+ UGFzc3dvcmQ6\r\n"), "{out}");
    assert!(out.contains("a1 OK [CAPABILITY"), "{out}");
    assert!(out.contains("a2 OK [READ-WRITE] SELECT completed"), "{out}");
}

/// The reserved rejection sentinel fails `AUTHENTICATE LOGIN` too, read
/// from the answer to the `Password:` prompt.
#[tokio::test]
async fn authenticate_login_with_reject_sentinel_fails() {
    let user = base64_encode(b"alice");
    let pass = base64_encode(b"saehrimnir-reject-auth");
    let script = format!(
        "a1 AUTHENTICATE LOGIN\r\n\
         {user}\r\n\
         {pass}\r\n\
         a2 SELECT \"INBOX\"\r\n\
         a3 LOGOUT\r\n"
    );
    let out = run_with_fixture(script.as_bytes()).await;
    assert!(out.contains("a1 NO [AUTHENTICATIONFAILED]"), "{out}");
    assert!(out.contains("a2 BAD"), "{out}");
}

/// A `*` answer to the `Password:` prompt cancels the exchange (RFC 3501
/// 6.2.2): tagged BAD, still unauthenticated, and the `*` is not read as
/// the next command.
#[tokio::test]
async fn authenticate_login_cancelled_at_password() {
    let user = base64_encode(b"alice");
    let script = format!(
        "a1 AUTHENTICATE LOGIN\r\n\
         {user}\r\n\
         *\r\n\
         a2 SELECT \"INBOX\"\r\n\
         a3 LOGOUT\r\n"
    );
    let out = run_with_fixture(script.as_bytes()).await;
    assert!(out.contains("a1 BAD AUTHENTICATE aborted"), "{out}");
    assert!(!out.contains("a1 OK"), "{out}");
    assert!(out.contains("a2 BAD"), "{out}");
}

// ── Shared folders (NAMESPACE / ACL / #user namespace) ──────────────
//
// The imap-shared fixture makes bob's inbox visible to alice (primary)
// via an `[[acl]]` grant. A default connection binds to alice.

/// NAMESPACE advertises the personal + other-users prefixes a client
/// walks to discover shared folders.
#[tokio::test]
async fn namespace_advertises_personal_and_other_users() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 NAMESPACE\r\n\
        a3 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared.toml", script).await;
    assert!(
        out.contains("* NAMESPACE ((\"\" \"/\")) ((\"#user/\" \"/\")) NIL\r\n"),
        "got: {out}"
    );
    assert!(out.contains("a2 OK NAMESPACE completed\r\n"), "got: {out}");
}

/// A personal-only fixture (no `[[acl]]`, no scripted `acl_grant`, no
/// non-personal account) advertises NO other-users namespace: clients
/// see the common personal-server NAMESPACE shape and never learn a
/// `#user/` root that could not possibly grow folders.
#[tokio::test]
async fn namespace_stays_personal_only_without_shared_surface() {
    let script = b"\
        a1 LOGIN \"alice\" \"hunter2\"\r\n\
        a2 NAMESPACE\r\n\
        a3 LOGOUT\r\n";
    let out = run_with_fixture(script).await;
    assert!(
        out.contains("* NAMESPACE ((\"\" \"/\")) NIL NIL\r\n"),
        "got: {out}"
    );
    assert!(out.contains("a2 OK NAMESPACE completed\r\n"), "got: {out}");
}

/// `LIST "" "#user/*"` enumerates the shared folder, while a bare
/// `LIST "" "*"` stays personal-only (the other-users namespace is
/// only walked when named).
#[tokio::test]
async fn list_shared_namespace_scopes_to_user_prefix() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 LIST \"\" \"*\"\r\n\
        a3 LIST \"\" \"#user/*\"\r\n\
        a4 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared.toml", script).await;

    // Alice's personal INBOX is listed on the bare `*`, bob's shared
    // folder is not.
    let after_a2 = out.split("a2 OK LIST completed").next().unwrap();
    assert!(after_a2.contains("\"INBOX\""), "own inbox missing: {out}");
    assert!(
        !after_a2.contains("#user/"),
        "bare LIST leaked shared folder: {out}"
    );

    // The `#user/*` pattern surfaces bob's shared inbox with its role
    // attribute, and does NOT re-list alice's own INBOX.
    let a3 = out
        .split("a2 OK LIST completed")
        .nth(1)
        .unwrap()
        .split("a3 OK LIST completed")
        .next()
        .unwrap();
    assert!(
        a3.contains("* LIST (\\Inbox) \"/\" \"#user/bob@example.com/INBOX\"\r\n"),
        "shared inbox missing: {out}"
    );
    assert!(
        !a3.contains("\"INBOX\"\r\n"),
        "own inbox leaked into #user listing: {out}"
    );
}

#[tokio::test]
async fn list_matches_relative_patterns_on_decoded_paths() {
    let out = run_with_lua_scenario(
        r##"
        fixture({ name = "list-paths" })
        account({ id = "me", name = "me@example.com", primary = true })
        mailbox({ id = "work", name = "Café%" })
        mailbox({ id = "other", name = "CaféX" })
        mailbox({ id = "child", name = "#Draft/2026", parent_id = "work" })
        mailbox({ id = "nested", name = "End", parent_id = "child" })
        mailbox({ id = "other-child", name = "#Draft/2026", parent_id = "other" })
        "##,
        b"a LOGIN me p\r\n\
          b LIST caf&AOk-% %\r\n\
          c LIST caf&AOk-%/ /#D%2026\r\n\
          d LIST caf&AOk-%/ *aft%/E*d\r\n\
          e LIST caf&AOk-%/ \"\"\r\n\
          f LOGOUT\r\n",
    )
    .await;
    let child = "* LIST () \"/\" \"Caf&AOk-%/#Draft~2F2026\"";
    for (from, to, expected) in [
        ("a", "b", child),
        ("b", "c", child),
        ("c", "d", "* LIST () \"/\" \"Caf&AOk-%/#Draft~2F2026/End\""),
        ("d", "e", "* LIST (\\Noselect) \"/\" \"\""),
    ] {
        let lines: Vec<_> = window(&out, from, to)
            .lines()
            .filter(|line| line.starts_with("* LIST"))
            .collect();
        assert_eq!(lines, [expected], "{out}");
    }
}

#[tokio::test]
async fn list_shared_percent_projects_only_lookup_visible_hierarchy() {
    let out = run_with_lua_scenario(
        r##"
        fixture({ name = "list-shares" })
        account({ id = "me", name = "me@example.com", primary = true })
        account({ id = "owner", name = "bob%tag@example.com" })
        account({ id = "hidden", name = "hidden@example.com" })
        mailbox({ id = "personal", name = "#user", account_id = "me" })
        mailbox({ id = "work", name = "Work", account_id = "owner" })
        mailbox({ id = "item", name = "Item", parent_id = "work", account_id = "owner" })
        mailbox({ id = "other", name = "Other", parent_id = "work", account_id = "owner" })
        mailbox({ id = "secret", name = "Secret", account_id = "hidden" })
        acl({ mailbox_id = "item", identifier = "me", rights = "lr" })
        acl({ mailbox_id = "other", identifier = "me", rights = "lr" })
        acl({ mailbox_id = "secret", identifier = "me", rights = "r" })
        "##,
        b"a LOGIN me p\r\n\
          b LIST \"\" %\r\n\
          c LIST \"\" *#user/*\r\n\
          d LIST #USER %\r\n\
          e LIST #user/bob%tag@example.com/ %\r\n\
          f LIST ~00#user/ #user/%/%/I*\r\n\
          g LIST #user/bob%tag@example.com/Work \"\"\r\n\
          h LOGOUT\r\n",
    )
    .await;
    for (from, to, expected) in [
        ("a", "b", Some("* LIST () \"/\" \"~00#user\"")),
        ("b", "c", None),
        (
            "c",
            "d",
            Some("* LIST (\\Noselect) \"/\" \"#user/bob%tag@example.com\""),
        ),
        (
            "d",
            "e",
            Some("* LIST (\\Noselect) \"/\" \"#user/bob%tag@example.com/Work\""),
        ),
        (
            "e",
            "f",
            Some("* LIST () \"/\" \"#user/bob%tag@example.com/Work/Item\""),
        ),
        ("f", "g", Some("* LIST (\\Noselect) \"/\" \"#user/\"")),
    ] {
        let lines: Vec<_> = window(&out, from, to)
            .lines()
            .filter(|line| line.starts_with("* LIST"))
            .collect();
        assert_eq!(lines, expected.as_slice(), "{out}");
    }
}

/// MYRIGHTS reports full owner rights on a personal mailbox and the
/// granted rights on a shared folder; GETACL lists owner + grants.
#[tokio::test]
async fn myrights_and_getacl_report_shared_grants() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 MYRIGHTS \"INBOX\"\r\n\
        a3 MYRIGHTS \"#user/bob@example.com/INBOX\"\r\n\
        a4 GETACL \"#user/bob@example.com/INBOX\"\r\n\
        a5 GETACL \"INBOX\"\r\n\
        a6 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared.toml", script).await;

    assert!(
        out.contains("* MYRIGHTS \"INBOX\" lrswipkxtea\r\n"),
        "own rights: {out}"
    );
    assert!(
        out.contains("* MYRIGHTS \"#user/bob@example.com/INBOX\" lr\r\n"),
        "shared rights: {out}"
    );
    // An `lr` grantee sees the mailbox but may not read its ACL: that
    // needs the administer right `a` (RFC 4314 section 4).
    assert!(!out.contains("* ACL \"#user/"), "grantee acl: {out}");
    assert!(
        out.contains("a4 NO [NOPERM] GETACL requires the administer right"),
        "grantee acl refusal: {out}"
    );
    // The owner holds `a` on its own mailbox.
    assert!(
        out.contains("* ACL \"INBOX\" \"alice@example.com\" lrswipkxtea\r\na5 OK GETACL completed"),
        "owner acl: {out}"
    );
}

#[tokio::test]
async fn getacl_escapes_the_mailbox_and_identifiers() {
    let out = run_with_lua_scenario(
        r#"
        fixture({ name = "acl-astrings" })
        account({ id = "owner", name = '"owner\\"one\\\\test"@example.com', primary = true })
        account({ id = "reader", name = '"reader\\"two\\\\test"@example.com' })
        mailbox({ id = "shared", name = 'Shared "notes"\\here', account_id = "owner" })
        acl({ mailbox_id = "shared", identifier = "reader" })
        "#,
        b"a1 LOGIN ignored ignored\r\na2 GETACL \"Shared \\\"notes\\\"\\\\here\"\r\na3 LOGOUT\r\n",
    )
    .await;
    assert!(
        out.contains(concat!(
            r#"* ACL "Shared \"notes\"\\here" "\"owner\\\"one\\\\test\"@example.com" lrswipkxtea "\"reader\\\"two\\\\test\"@example.com" lr"#,
            "\r\na2 OK GETACL completed"
        )),
        "{out}"
    );
}

/// GETACL with a grant carrying `a` lists the owner and every grant;
/// a grant with `a` but no `l` is concealed like an unknown mailbox
/// (RFC 4314 section 6: GETACL must not reveal what LIST would not).
#[tokio::test]
async fn getacl_needs_administer_and_hides_unlistable_mailboxes() {
    async fn run(rights: &str) -> String {
        let mut fix = fixture::load(std::path::Path::new("fixtures/imap-shared.toml")).unwrap();
        fix.acls[0].rights = rights.to_string();
        let fix = saehrimnir::shared::handle(fix);
        let (server, mut client) = tokio::io::duplex(32 * 1024);
        let (_tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut rx = rx;
            imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
        });
        client
            .write_all(
                b"a1 LOGIN \"alice\" \"pw\"\r\n\
                  a2 GETACL \"#user/bob@example.com/INBOX\"\r\n\
                  a3 GETACL \"#user/bob@example.com/Nope\"\r\n\
                  a4 LOGOUT\r\n",
            )
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        task.await.unwrap().unwrap();
        String::from_utf8(buf).unwrap()
    }

    let out = run("lra").await;
    assert!(
        out.contains(
            "* ACL \"#user/bob@example.com/INBOX\" \"bob@example.com\" lrswipkxtea \"alice@example.com\" lra\r\na2 OK GETACL completed"
        ),
        "administer grant: {out}"
    );
    assert!(
        out.contains("a3 NO GETACL unknown or inaccessible mailbox"),
        "unknown: {out}"
    );

    let out = run("ra").await;
    assert!(!out.contains("* ACL"), "unlistable: {out}");
    assert!(
        out.contains("a2 NO GETACL unknown or inaccessible mailbox"),
        "unlistable answers like unknown: {out}"
    );
}

/// SELECT + FETCH on a shared folder read the owner's messages while
/// the connection stays authenticated as the borrowing account.
#[tokio::test]
async fn select_and_fetch_shared_folder_reads_owner_messages() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        a3 UID FETCH 1:* (UID FLAGS BODY.PEEK[])\r\n\
        a4 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared.toml", script).await;

    assert!(
        out.contains("* 1 EXISTS\r\n"),
        "shared inbox should show bob's one message: {out}"
    );
    // Bob's grant to alice is `lr` - no write-shaped right - so the
    // SELECT opens this folder READ-ONLY and reports it in the tagged reply.
    assert!(
        out.contains("a2 OK [READ-ONLY] SELECT completed\r\n"),
        "select shared: {out}"
    );
    assert!(
        out.contains("a3 OK UID FETCH completed\r\n"),
        "fetch: {out}"
    );
    // Bob's message body, not alice's.
    assert!(out.contains("Subject: Bob shared"), "bob body: {out}");
    assert!(!out.contains("Alice private"), "leaked alice's mail: {out}");
}

/// A shared folder the viewer holds no grant on does not resolve, and
/// a write on a (read-only) shared selection is refused.
#[tokio::test]
async fn shared_folder_access_and_write_are_gated() {
    // Unknown shared path (bob has not shared a "Sent" folder) 404s.
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/Sent\"\r\n\
        a3 MYRIGHTS \"#user/bob@example.com/Sent\"\r\n\
        a4 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared.toml", script).await;
    assert!(
        out.contains("a2 NO SELECT unknown mailbox\r\n"),
        "got: {out}"
    );
    assert!(
        out.contains("a3 NO MYRIGHTS unknown or inaccessible mailbox\r\n"),
        "got: {out}"
    );

    // A write against a read-only shared selection is refused NOPERM.
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        a3 UID STORE 1 +FLAGS (\\Seen)\r\n\
        a4 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared.toml", script).await;
    assert!(
        out.contains("a3 NO [NOPERM]"),
        "shared write should be NOPERM: {out}"
    );
}

/// One fixture stages a read-only shared folder (`lr`) and a writable
/// one (`lrswipkxte`) side by side. The rights are fixture-driven, so
/// the two must behave differently on every rights-observing surface:
/// MYRIGHTS, GETACL, the SELECT access level, and the write gate.
#[tokio::test]
async fn shared_folder_rights_distinguish_readonly_from_writable() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 MYRIGHTS \"#user/bob@example.com/INBOX\"\r\n\
        a3 MYRIGHTS \"#user/bob@example.com/Projects\"\r\n\
        a4 GETACL \"#user/bob@example.com/Projects\"\r\n\
        a5 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/shared-rights.toml", script).await;
    assert!(
        out.contains("* MYRIGHTS \"#user/bob@example.com/INBOX\" lr\r\n"),
        "read-only rights: {out}"
    );
    assert!(
        out.contains("* MYRIGHTS \"#user/bob@example.com/Projects\" lrswipkxte\r\n"),
        "writable rights: {out}"
    );
    // Writable is still short of `a`, so the ACL itself stays the
    // owner's to read.
    assert!(
        out.contains("a4 NO [NOPERM] GETACL requires the administer right"),
        "acl listing: {out}"
    );

    // The read-only folder opens READ-ONLY and refuses a flag write.
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        a3 UID STORE 1 +FLAGS (\\Seen)\r\n\
        a4 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/shared-rights.toml", script).await;
    assert!(
        out.contains("a2 OK [READ-ONLY] SELECT completed\r\n"),
        "read-only select: {out}"
    );
    assert!(out.contains("a3 NO [NOPERM]"), "read-only write: {out}");

    // The writable folder opens READ-WRITE and accepts the same write,
    // which lands on the owner's message.
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/Projects\"\r\n\
        a3 UID STORE 1 +FLAGS (\\Seen)\r\n\
        a4 UID FETCH 1 (UID FLAGS)\r\n\
        a5 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/shared-rights.toml", script).await;
    assert!(
        out.contains("a2 OK [READ-WRITE] SELECT completed\r\n"),
        "writable select: {out}"
    );
    assert!(
        out.contains("a3 OK UID STORE completed\r\n"),
        "writable store should succeed: {out}"
    );
    assert!(!out.contains("NO [NOPERM]"), "unexpected refusal: {out}");
    assert!(out.contains("\\Seen"), "flag should have landed: {out}");
}

// -- client wire forms: raw read, conditional STORE, discard --------

/// A raw read sends `UID FETCH <uid> (BODY.PEEK[])` - no UID item - and
/// keys every response on its UID. RFC 3501 6.4.8 / RFC 9051 6.4.9
/// require the UID data item in every FETCH a UID command causes,
/// listed or not. Without it a client reads the tagged OK as "no answer
/// for that UID" and reports the message not found.
#[tokio::test]
async fn uid_fetch_body_peek_always_carries_uid() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 SELECT INBOX\r\n\
        A003 UID FETCH 2 (BODY.PEEK[])\r\n\
        A004 UID FETCH 1 (FLAGS)\r\n\
        A005 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(
        out.contains("* 2 FETCH (UID 2 BODY[] {"),
        "raw read response must name its UID: {out}"
    );
    assert!(
        out.contains("* 1 FETCH (UID 1 FLAGS ("),
        "every UID FETCH response carries UID: {out}"
    );
    assert!(out.contains("A003 OK UID FETCH completed\r\n"), "{out}");
}

#[tokio::test]
async fn uid_fetch_partial_body_peek_uses_rfc822_octets() {
    let script = b"\
        a1 LOGIN u p\r\n\
        a2 SELECT INBOX\r\n\
        a3 UID FETCH 2 (BODY.PEEK[])\r\n\
        a4 UID FETCH 2 (BODY.PEEK[]<0.4194304>)\r\n\
        a5 UID FETCH 2 (BODY.PEEK[]<0.4> BODY.PEEK[]<4.4294967295>)\r\n\
        a6 UID FETCH 2 BODY.PEEK[]<4294967295.4294967295>\r\n\
        a7 UID FETCH 2 (FLAGS BODY.PEEK[]<0.0>)\r\n\
        a8 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    let (_, whole) = out.split_once("* 2 FETCH (UID 2 BODY[] {").unwrap();
    let (len, whole) = whole.split_once("}\r\n").unwrap();
    let len: usize = len.parse().unwrap();
    let full = &whole[..len];
    assert!(out.contains(&format!(
        "* 2 FETCH (UID 2 BODY[]<0> {{{len}}}\r\n{full})\r\na4 OK UID FETCH completed\r\n"
    )));
    let (head, tail) = full.split_at(4);
    assert!(out.contains(&format!(
        "* 2 FETCH (UID 2 BODY[]<0> {{4}}\r\n{head} BODY[]<4> {{{}}}\r\n{tail})\r\na5 OK UID FETCH completed\r\n",
        tail.len()
    )));
    assert!(out.contains("* 2 FETCH (UID 2 BODY[]<4294967295> {0}\r\n)\r\na6 OK"));
    assert!(out.contains("a7 BAD UID FETCH bad attribute list\r\n"));
}

/// After an expunge the remaining message's sequence number and UID
/// differ. The raw read must answer under the UID it was asked for.
#[tokio::test]
async fn uid_store_and_fetch_address_uids_not_positions_after_expunge() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 SELECT INBOX\r\n\
        A003 UID STORE 1 +FLAGS.SILENT (\\Deleted)\r\n\
        A004 UID EXPUNGE 1\r\n\
        A005 UID STORE 2 +FLAGS (\\Seen)\r\n\
        A006 UID FETCH 2 (BODY.PEEK[])\r\n\
        A007 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("* 1 EXPUNGE\r\n"), "{out}");
    // email-002 is now sequence 1 but still UID 2.
    assert!(
        out.contains("* 1 FETCH (UID 2 FLAGS (\\Flagged \\Seen))\r\n"),
        "STORE must resolve UID 2 through the UID history: {out}"
    );
    assert!(out.contains("* 1 FETCH (UID 2 BODY[] {"), "{out}");
}

/// `UID MOVE` into a mailbox the message already belongs to keeps the
/// UID it holds there (COPYUID names it) instead of minting a second
/// slot: one email must stay ONE message of the target, or a later
/// expunge (which retires one slot) leaves a ghost UID behind and the
/// sequence numbers of every later message drift.
#[tokio::test]
async fn uid_move_into_mailbox_already_holding_message_reuses_its_uid() {
    let scenario = r#"
        fixture({ name = "move-dup" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        mailbox({ id = "mb-arch", name = "Archive", role = "archive" })
        email({ id = "e0", mailbox_ids = {"mb-arch"}, received_at = "2026-01-14T10:00:00Z", body_text = "x" })
        email({ id = "e1", mailbox_ids = {"mb-inbox", "mb-arch"}, received_at = "2026-01-15T10:00:00Z", body_text = "y" })
        email({ id = "e2", mailbox_ids = {"mb-arch"}, received_at = "2026-01-16T10:00:00Z", body_text = "z" })
    "#;
    let imap_script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID MOVE 1 \"Archive\"\r\n\
        d SELECT \"Archive\"\r\n\
        e UID STORE 2 +FLAGS.SILENT (\\Deleted)\r\n\
        f UID EXPUNGE 2\r\n\
        g UID FETCH 1:* (UID)\r\n\
        q LOGOUT\r\n";
    let out = run_with_lua_scenario(scenario, imap_script).await;
    // e1 already held Archive UID 2; the move reports it, not a new 4.
    // COPYUID rides an untagged OK sent before the expunge report (RFC
    // 9051 section 6.4.8); the tagged OK carries HIGHESTMODSEQ instead.
    let c = window(&out, "b", "c");
    let copyuid = c.find("* OK [COPYUID 1 1 2] Moved\r\n").expect(&out);
    let expunge = c.find("* 1 EXPUNGE\r\n").expect(&out);
    assert!(copyuid < expunge, "{out}");
    assert!(out.contains("c OK [HIGHESTMODSEQ "), "{out}");
    assert!(!out.contains("c OK [COPYUID"), "{out}");
    assert!(out.contains("* 3 EXISTS\r\n"), "no duplicate slot: {out}");
    // Expunging e1 removes it from Archive entirely.
    assert!(out.contains("* 2 EXPUNGE\r\n"), "{out}");
    assert!(out.contains("* 1 FETCH (UID 1)\r\n"), "{out}");
    assert!(out.contains("* 2 FETCH (UID 3)\r\n"), "{out}");
    assert!(!out.contains("FETCH (UID 4)"), "ghost uid survived: {out}");
}

/// Serve one connection over `fix`, so several sessions (different
/// logins) can see each other's writes.
async fn run_session(fix: saehrimnir::shared::FixtureHandle, script: &[u8]) -> String {
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

fn shared_copy_fixture() -> saehrimnir::shared::FixtureHandle {
    saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/imap-shared-copy.toml")).unwrap(),
    )
}

/// A COPY / MOVE from a shared `#user/` selection into the borrower's
/// own mailbox (a client's bulk move out of a shared folder) mints a new
/// message in the borrower's account, since one fixture email cannot
/// belong to two accounts. COPY leaves the owner's message alone; MOVE
/// then expunges it from the shared folder, and it is destroyed as its
/// last membership went.
#[tokio::test]
async fn shared_selection_copy_into_own_mailbox_mints_an_owned_copy() {
    let fix = shared_copy_fixture();
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/Projects\"\r\n\
        a3 UID COPY 1 \"INBOX\"\r\n\
        a4 UID FETCH 1 (UID)\r\n\
        a5 UID MOVE 1 \"INBOX\"\r\n\
        a6 SELECT INBOX\r\n\
        a7 UID FETCH 1:* (UID ENVELOPE)\r\n\
        a8 LOGOUT\r\n";
    let out = run_session(Arc::clone(&fix), script).await;
    assert!(
        out.contains("a3 OK [COPYUID 1 1 2] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("* 1 FETCH (UID 1)\r\n"),
        "source intact: {out}"
    );
    let a5 = window(&out, "a4", "a5");
    let copyuid = a5.find("* OK [COPYUID 1 1 3] Moved\r\n").expect(&out);
    let expunge = a5.find("* 1 EXPUNGE\r\n").expect(&out);
    assert!(copyuid < expunge, "{out}");
    assert!(out.contains("a5 OK [HIGHESTMODSEQ "), "{out}");
    let inbox = window(&out, "a6", "a8");
    for uid in 1..=3 {
        assert!(inbox.contains(&format!("FETCH (UID {uid} ")), "{inbox}");
    }
    assert_eq!(inbox.matches("Bob writable").count(), 2, "{inbox}");

    let guard = fix.read().unwrap();
    assert!(
        !guard.emails.iter().any(|e| e.id == "email-bob-002"),
        "the moved source left its only mailbox"
    );
    let copies: Vec<_> = guard
        .emails
        .iter()
        .filter(|e| e.subject.as_deref() == Some("Bob writable"))
        .collect();
    assert_eq!(copies.len(), 2);
    for copy in copies {
        assert_eq!(copy.account_id, "account-alice");
        assert_eq!(copy.mailbox_ids, ["mbx-alice-inbox"]);
        assert!(copy.id.starts_with("mock-email-"), "{}", copy.id);
    }
}

/// A cross-owner copy is a new message, so it carries only the flags the
/// caller could set on the target (RFC 4314 section 4): alice's `\Seen`
/// `\Flagged` message keeps both in bob's writable Projects and loses
/// both in the `lri` Archive, which grants neither `s` nor `w`. Bob reads
/// the result in his own session.
#[tokio::test]
async fn cross_owner_copy_keeps_only_the_flags_the_target_allows() {
    let fix = shared_copy_fixture();
    let alice = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT INBOX\r\n\
        a3 UID COPY 1 \"#user/bob@example.com/Archive\"\r\n\
        a4 UID COPY 1 \"#user/bob@example.com/Projects\"\r\n\
        a5 UID FETCH 1 (FLAGS)\r\n\
        a6 LOGOUT\r\n";
    let out = run_session(Arc::clone(&fix), alice).await;
    assert!(
        out.contains("a3 OK [COPYUID 1 1 1] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("a4 OK [COPYUID 1 1 2] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("* 1 FETCH (UID 1 FLAGS (\\Flagged \\Seen))\r\n"),
        "{out}"
    );

    let bob = b"\
        b1 LOGIN \"bob@example.com\" \"pw\"\r\n\
        b2 SELECT Archive\r\n\
        b3 UID FETCH 1 (FLAGS)\r\n\
        b4 SELECT Projects\r\n\
        b5 UID FETCH 2 (FLAGS)\r\n\
        b6 LOGOUT\r\n";
    let out = run_session(fix, bob).await;
    assert!(out.contains("* 1 FETCH (UID 1 FLAGS ())\r\n"), "{out}");
    assert!(
        out.contains("* 2 FETCH (UID 2 FLAGS (\\Flagged \\Seen))\r\n"),
        "{out}"
    );
}

/// `APPEND` is how a client saves a draft (`(\Draft)` into Drafts) and
/// files a sent message (`(\Seen)` into Sent). The message lands as a
/// new email with APPENDUID (RFC 4315) in the authenticated account's
/// namespace, `#user/` targets included; refusals mirror COPY's target
/// checks; the request log carries the mailbox and size, never the
/// message.
#[tokio::test]
async fn append_files_a_message_and_reports_appenduid() {
    use saehrimnir::request_log::RequestLog;

    let message = "From: alice@example.com\r\nTo: bob@example.com\r\nSubject: Draft one\r\nMessage-ID: <d1@example.com>\r\n\r\nSecret draft body.\r\n";
    let n = message.len();
    let script = format!(
        "a1 LOGIN \"alice\" \"pw\"\r\n\
         a2 APPEND INBOX (\\Draft) \"05-Feb-2026 09:30:00 +0100\" {{{n}}}\r\n{message}\r\n\
         a3 APPEND \"#user/bob@example.com/Archive\" (\\Seen) {{{n}}}\r\n{message}\r\n\
         a4 APPEND \"#user/bob@example.com/INBOX\" {{{n}}}\r\n{message}\r\n\
         a5 APPEND Nope {{{n}}}\r\n{message}\r\n\
         a6 APPEND \"#user/bob@example.com/Hidden\" {{{n}}}\r\n{message}\r\n\
         a7 SELECT INBOX\r\n\
         a8 UID FETCH 2 (FLAGS INTERNALDATE BODY[])\r\n\
         b1 APPEND INBOX (\\Recent) {{{n}}}\r\n{message}\r\n\
         b2 APPEND INBOX (bad\"flag) {{{n}}}\r\n{message}\r\n\
         b3 APPEND INBOX \"31-Feb-2026 99:00:00 +0100\" {{{n}}}\r\n{message}\r\n\
         b4 APPEND INBOX \"05-Feb-2026 09:30:00 +0170\" {{{n}}}\r\n{message}\r\n\
         b5 APPEND INBOX \"05-Feb-2026 25:00:00 +0100\" {{{n}}}\r\n{message}\r\n\
         b6 APPEND INBOX \"+5-Feb-2026 09:30:00 +0100\" {{{n}}}\r\n{message}\r\n\
         b7 APPEND INBOX \"05-Feb-2026 09:30:00 +2500\" {{{n}}}\r\n{message}\r\n\
         b8 STATUS INBOX (MESSAGES UIDNEXT)\r\n\
         a9 LOGOUT\r\n"
    );
    let log = RequestLog::default();
    let fix = shared_copy_fixture();
    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let (_tx, rx) = watch::channel(false);
    let handles = imap::Handles {
        request_log: log.clone(),
        ..imap::Handles::new(Arc::clone(&fix))
    };
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, handles, &mut rx).await
    });
    client.write_all(script.as_bytes()).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    let out = String::from_utf8(buf).unwrap();

    assert!(
        out.contains("a2 OK [APPENDUID 1 2] APPEND completed\r\n"),
        "{out}"
    );
    // `lri` target: filed, without the `\Seen` alice may not set there.
    assert!(
        out.contains("a3 OK [APPENDUID 1 1] APPEND completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("a4 NO [NOPERM] APPEND not permitted on the target folder"),
        "{out}"
    );
    assert!(out.contains("a5 NO [TRYCREATE]"), "{out}");
    assert!(out.contains("a6 NO [NOPERM] APPEND target"), "{out}");
    // The stored message is served back byte for byte.
    assert!(
        out.contains(&format!(
            "* 2 FETCH (UID 2 FLAGS (\\Draft) INTERNALDATE \"05-Feb-2026 08:30:00 +0000\" BODY[] {{{n}}}\r\n{message})\r\n"
        )),
        "{out}"
    );
    // A flag no client may set, a non-atom keyword, an impossible date
    // and an offset past 59 minutes are all BAD, never a panic or a
    // stored message.
    for tag in ["b1", "b2", "b3", "b4", "b5", "b6", "b7"] {
        assert!(out.contains(&format!("{tag} BAD APPEND expects")), "{out}");
    }
    assert!(
        out.contains("* STATUS \"INBOX\" (MESSAGES 2 UIDNEXT 3)\r\n"),
        "no refused APPEND stored anything: {out}"
    );

    let guard = fix.read().unwrap();
    let archived = guard
        .emails
        .iter()
        .find(|e| e.mailbox_ids == ["mbx-bob-archive"])
        .expect("filed into bob's archive");
    assert_eq!(archived.account_id, "account-bob");
    assert!(archived.keywords.is_empty(), "lri sets no flags");
    drop(guard);

    let appends: Vec<_> = log
        .snapshot()
        .into_iter()
        .filter(|e| e.command == "APPEND")
        .collect();
    assert_eq!(appends.len(), 12);
    assert_eq!(appends[0].detail["args"], format!("\"INBOX\" {n} octets"));
    for entry in &appends {
        assert!(
            !entry.detail.to_string().contains("Secret draft body"),
            "{entry:?}"
        );
    }
}

/// COPYUID on `UID COPY` names only the UIDs the copy assigned. A
/// message already in the target (a re-copy, or a copy into the
/// selected mailbox) gains no slot - one email holds at most one UID per
/// mailbox - so it is left out of the pairs, and a COPY that assigned
/// nothing is a bare OK. A target the viewer may insert into but not
/// SELECT (no `r`) gets no COPYUID at all (RFC 4315 section 3). A
/// reversed range (`2:1`) is the same set as `1:2` (RFC 3501 section 9).
#[tokio::test]
async fn uid_copy_copyuid_names_only_assigned_uids() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/Projects\"\r\n\
        a3 UID COPY 1 \"#user/bob@example.com/Projects\"\r\n\
        a4 UID COPY 1 \"#user/bob@example.com/Archive\"\r\n\
        a5 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        a6 UID COPY 1:* \"#user/bob@example.com/Projects\"\r\n\
        a7 UID COPY 1 \"#user/bob@example.com/Projects\"\r\n\
        a8 LOGOUT\r\n";
    let mut fix = fixture::load(std::path::Path::new("fixtures/imap-shared-copy.toml")).unwrap();
    // Archive: insert without read.
    fix.acls[2].rights = "li".to_string();
    let fix = saehrimnir::shared::handle(fix);
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    let out = String::from_utf8(buf).unwrap();

    assert!(
        out.contains("a3 OK UID COPY completed\r\n"),
        "self-copy: {out}"
    );
    assert!(
        out.contains("a4 OK UID COPY completed\r\n"),
        "no r on target: {out}"
    );
    assert!(
        out.contains("a6 OK [COPYUID 1 1 2] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("a7 OK UID COPY completed\r\n"),
        "re-copy: {out}"
    );
}

/// A reversed UID range names the same messages as its ascending form.
#[tokio::test]
async fn reversed_uid_range_matches_like_ascending() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH 2:1 (UID)\r\n\
        d UID FETCH 1:2 (UID)\r\n\
        e UID FETCH *:2 (UID)\r\n\
        f UID FETCH 2:* (UID)\r\n\
        g LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    let strip = |s: &str| s.split_once("\r\n").map_or("", |(_, r)| r).to_string();
    let c = strip(window(&out, "b", "c"));
    let d = strip(window(&out, "c", "d"));
    let e = strip(window(&out, "d", "e"));
    let f = strip(window(&out, "e", "f"));
    assert!(c.contains(" FETCH (UID 1)"), "{out}");
    assert_eq!(c, d, "{out}");
    assert!(e.contains(" FETCH (UID 2)"), "{out}");
    assert_eq!(e, f, "{out}");
}

/// `*` is the UID of the mailbox's last message (RFC 3501 section 9):
/// a bare `*` and `*:*` name only it, and a range whose low end lies
/// past it (`99:*`) still names it rather than nothing.
#[tokio::test]
async fn star_uid_names_the_last_message() {
    let script = b"\
        a LOGIN \"u\" \"p\"\r\n\
        b SELECT \"INBOX\"\r\n\
        c UID FETCH * (UID)\r\n\
        d UID FETCH *:* (UID)\r\n\
        e UID FETCH 99:* (UID)\r\n\
        f LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    for (from, to) in [("b", "c"), ("c", "d"), ("d", "e")] {
        let w = window(&out, from, to);
        assert!(w.contains("* 2 FETCH (UID 2)"), "{from}..{to}: {out}");
        assert!(!w.contains("(UID 1)"), "{from}..{to}: {out}");
    }
}

/// COPY's `i` right is judged on the DESTINATION (RFC 4314 section 4),
/// so a read-only (`lr`) shared source copies into a same-owner
/// insert-only (`lri`) shared target, addressed by its `#user/` name.
#[tokio::test]
async fn shared_copy_from_read_only_source_into_same_owner_target() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        a3 UID COPY 1 \"#user/bob@example.com/Archive\"\r\n\
        a4 UID COPY 1 \"#user/BOB@EXAMPLE.COM/Projects\"\r\n\
        a5 UID FETCH 1 (UID)\r\n\
        a6 SELECT \"#user/bob@example.com/Archive\"\r\n\
        a7 UID FETCH 1:* (UID)\r\n\
        a8 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared-copy.toml", script).await;
    assert!(
        out.contains("a3 OK [COPYUID 1 1 1] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("a4 OK [COPYUID 1 1 2] UID COPY completed\r\n"),
        "case-insensitive name: {out}"
    );
    assert!(out.contains("a5 OK"), "{out}");
    let archive = out.split("a5 OK").nth(1).unwrap();
    assert!(
        archive.contains("* 1 EXISTS\r\n"),
        "copied into archive: {archive}"
    );
    assert!(archive.contains("* 1 FETCH (UID 1)\r\n"), "{archive}");
}

/// MOVE needs `t` + `e` on the source and `i` on the target (RFC 6851
/// section 4.2). Each refusal names the side that is short.
#[tokio::test]
async fn shared_move_checks_source_and_target_rights() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        a3 UID MOVE 1 \"#user/bob@example.com/Archive\"\r\n\
        a4 SELECT \"#user/bob@example.com/Projects\"\r\n\
        a5 UID MOVE 1 \"#user/bob@example.com/INBOX\"\r\n\
        a6 UID COPY 1 \"#user/bob@example.com/INBOX\"\r\n\
        a7 UID MOVE 1 \"#user/bob@example.com/Archive\"\r\n\
        a8 SELECT \"#user/bob@example.com/Archive\"\r\n\
        a9 UID MOVE 1 \"#user/bob@example.com/Archive\"\r\n\
        b1 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared-copy.toml", script).await;
    assert!(
        out.contains("a3 NO [NOPERM] UID MOVE not permitted on the selected folder (requires \"te\", holds \"lr\")"),
        "{out}"
    );
    assert!(
        out.contains("a5 NO [NOPERM] UID MOVE not permitted on the target folder (requires \"i\", holds \"lr\")"),
        "{out}"
    );
    assert!(
        out.contains("a6 NO [NOPERM] UID COPY not permitted on the target folder"),
        "{out}"
    );
    assert!(out.contains("* 1 EXPUNGE\r\n"), "{out}");
    assert!(out.contains("* OK [COPYUID 1 1 1] Moved\r\n"), "{out}");
    assert!(out.contains("a7 OK [HIGHESTMODSEQ "), "{out}");
    // MOVE into the selection itself is COPY-shaped: `i` on the target
    // suffices, the source's missing `t` / `e` does not refuse it.
    assert!(out.contains("a9 OK UID MOVE completed"), "{out}");
}

/// Target resolution distinguishes a real mailbox the viewer holds no
/// grant on (NOPERM, as SELECT does) from an unknown name (TRYCREATE).
/// A target of a different owner than the selection is served: a new
/// message is minted in the target's account (Projects already holds
/// UID 1, so the copy is UID 2 and the move's copy UID 3).
#[tokio::test]
async fn shared_copy_target_resolution_outcomes() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/Projects\"\r\n\
        a3 UID COPY 1 \"#user/bob@example.com/Hidden\"\r\n\
        a4 UID COPY 1 \"#user/bob@example.com/Nope\"\r\n\
        a5 SELECT INBOX\r\n\
        a6 UID COPY 1 \"#user/bob@example.com/Projects\"\r\n\
        a7 UID MOVE 1 \"#user/bob@example.com/Projects\"\r\n\
        a8 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-shared-copy.toml", script).await;
    assert!(out.contains("a3 NO [NOPERM] UID COPY target"), "{out}");
    assert!(out.contains("a4 NO [TRYCREATE]"), "{out}");
    assert!(
        out.contains("a6 OK [COPYUID 1 1 2] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(out.contains("* OK [COPYUID 1 1 3] Moved\r\n"), "{out}");
    assert!(out.contains("a7 OK [HIGHESTMODSEQ "), "{out}");
}

/// A client guards every STORE with the MODSEQ its CONDSTORE inventory
/// cached: `UID STORE <uid> (UNCHANGEDSINCE <modseq>) <op> (<flags>)`.
/// The draft discard is that STORE of `\Deleted` followed by
/// `UID EXPUNGE`. Before the modifier parsed, the STORE replied BAD and
/// the discard surfaced as "account operation failed".
#[tokio::test]
async fn uid_store_unchangedsince_applies_then_reports_modified() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 SELECT INBOX (CONDSTORE)\r\n\
        A003 UID FETCH 1:* (UID FLAGS ENVELOPE RFC822.SIZE MODSEQ)\r\n\
        A004 UID STORE 2 (UNCHANGEDSINCE 1) +FLAGS.SILENT (\\Deleted)\r\n\
        A005 UID STORE 2 (UNCHANGEDSINCE 1) +FLAGS (\\Seen)\r\n\
        A006 UID EXPUNGE 2\r\n\
        A007 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("MODSEQ (1)"), "baseline modseq: {out}");
    // Guard passes: applied, and the silent store still reports the new
    // MODSEQ (RFC 7162 3.1.3) without FLAGS.
    let a4 = out.split("A003 OK").nth(1).unwrap();
    let a4 = &a4[..a4.find("A004 OK").expect("A004 must complete OK")];
    assert!(a4.contains("* 2 FETCH (UID 2 MODSEQ ("), "{a4}");
    assert!(!a4.contains("FLAGS"), "silent store emits no FLAGS: {a4}");
    assert!(!a4.contains("MODSEQ (1)"), "modseq must advance: {a4}");
    // Guard fails now that the message moved past modseq 1.
    assert!(
        out.contains("A005 OK [MODIFIED 2] "),
        "stale UNCHANGEDSINCE must be refused with MODIFIED: {out}"
    );
    assert!(out.contains("* 2 EXPUNGE\r\n"), "{out}");
    assert!(out.contains("A006 OK UID EXPUNGE completed\r\n"), "{out}");
}

#[tokio::test]
async fn uid_store_rejects_malformed_modifier() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 SELECT INBOX\r\n\
        A003 UID STORE 2 (NOTAMODIFIER 1) +FLAGS (\\Seen)\r\n\
        A004 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("A003 BAD "), "{out}");
}

/// A QRESYNC session can request earlier removals with
/// `(CHANGEDSINCE n VANISHED)`. Live expunges report `* VANISHED`
/// (RFC 7162 3.2.6 / 3.2.10).
#[tokio::test]
async fn qresync_expunge_and_fetch_report_vanished() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 ENABLE QRESYNC\r\n\
        A003 SELECT INBOX\r\n\
        A004 UID STORE 1 +FLAGS.SILENT (\\Deleted)\r\n\
        A005 UID EXPUNGE 1\r\n\
        A006 UID FETCH 1:* (FLAGS) (CHANGEDSINCE 1 VANISHED)\r\n\
        A007 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(!out.contains(" EXPUNGE\r\n"), "{out}");
    assert!(out.contains("* VANISHED 1\r\n"), "{out}");
    assert!(out.contains("* VANISHED (EARLIER) 1\r\n"), "{out}");
    assert!(out.contains("A006 OK UID FETCH completed\r\n"), "{out}");
}

#[tokio::test]
async fn vanished_modifier_without_qresync_is_bad() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 SELECT INBOX\r\n\
        A003 UID FETCH 1:* (FLAGS) (CHANGEDSINCE 1 VANISHED)\r\n\
        A004 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(out.contains("A003 BAD "), "{out}");
}

// -- Mailbox incarnations: UIDVALIDITY across delete + recreate -----

/// The transcript between the tagged completion of `from` and that of
/// `to` (exclusive), i.e. the untagged responses `to` caused.
fn window<'a>(out: &'a str, from: &str, to: &str) -> &'a str {
    let start = out.find(&format!("{from} OK")).expect("from tag completes");
    let rest = &out[start..];
    let end = rest.find(&format!("{to} OK")).expect("to tag completes");
    &rest[..end]
}

/// RFC 3501 2.3.1.1: a mailbox deleted and recreated under the same name
/// must not let the old `(UIDVALIDITY, UID)` names resolve. Staged in
/// a client's command forms: the old incarnation holds UID 1, is emptied
/// and DELETEd, and a CREATE of the same name comes back with a strictly
/// greater UIDVALIDITY and a fresh UID space starting at 1. A QRESYNC
/// SELECT carrying the OLD UIDVALIDITY is not answered with VANISHED
/// (RFC 7162 3.2.5.1), and the old UID 1 fetches nothing. COPYUID names
/// the destination incarnation. A client treats the changed
/// UIDVALIDITY at the same name as a recreate and drops the old
/// incarnation's cursor and MODSEQ cache.
#[tokio::test]
async fn deleted_and_recreated_mailbox_gets_new_uidvalidity_and_uid_space() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 ENABLE QRESYNC\r\n\
        A003 CREATE \"Projects\"\r\n\
        A004 SELECT \"Projects\" (CONDSTORE)\r\n\
        A005 CLOSE\r\n\
        A006 SELECT \"INBOX\" (CONDSTORE)\r\n\
        A007 UID MOVE 1 \"Projects\"\r\n\
        A008 SELECT \"Projects\" (CONDSTORE)\r\n\
        A009 UID STORE 1 +FLAGS.SILENT (\\Deleted)\r\n\
        A010 UID EXPUNGE 1\r\n\
        A011 CLOSE\r\n\
        A012 DELETE \"Projects\"\r\n\
        A013 CREATE \"Projects\"\r\n\
        A014 STATUS \"Projects\" (UIDNEXT UIDVALIDITY)\r\n\
        A015 SELECT \"Projects\" (QRESYNC (1 1 1))\r\n\
        A016 UID FETCH 1 (FLAGS)\r\n\
        A017 CLOSE\r\n\
        A018 SELECT \"INBOX\" (CONDSTORE)\r\n\
        A019 UID MOVE 2 \"Projects\"\r\n\
        A020 STATUS \"INBOX\" (UIDVALIDITY)\r\n\
        A021 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;

    // First incarnation: UIDVALIDITY 1, the moved message lands at UID 1.
    assert!(
        window(&out, "A003", "A004").contains("* OK [UIDVALIDITY 1] "),
        "{out}"
    );
    // Under QRESYNC the untagged COPYUID still precedes the VANISHED
    // report.
    let a007 = window(&out, "A006", "A007");
    let copyuid = a007.find("* OK [COPYUID 1 1 1] Moved\r\n").expect(&out);
    let vanished = a007.find("* VANISHED 1\r\n").expect(&out);
    assert!(copyuid < vanished, "{out}");
    assert!(out.contains("A007 OK [HIGHESTMODSEQ "), "{out}");
    // RFC 7162 3.2.9: under QRESYNC an expunge that removed something
    // carries the updated HIGHESTMODSEQ, past the one the MOVE reported.
    let hms = |tag: &str, verb: &str| -> u64 {
        let start = out.find(&format!("{tag} OK [HIGHESTMODSEQ ")).expect(&out) + tag.len() + 19;
        let end = start
            + out[start..]
                .find(&format!("] {verb} completed"))
                .expect(&out);
        out[start..end].parse().expect(&out)
    };
    assert!(
        hms("A010", "UID EXPUNGE") > hms("A007", "UID MOVE"),
        "{out}"
    );
    assert!(out.contains("A012 OK DELETE completed\r\n"), "{out}");
    assert!(out.contains("A013 OK CREATE completed\r\n"), "{out}");

    // Second incarnation: strictly greater UIDVALIDITY, fresh UID space.
    assert!(
        out.contains("* STATUS \"Projects\" (UIDNEXT 1 UIDVALIDITY 2)\r\n"),
        "{out}"
    );
    let reselect = window(&out, "A014", "A015");
    assert!(reselect.contains("* OK [UIDVALIDITY 2] "), "{reselect}");
    assert!(reselect.contains("* OK [UIDNEXT 1] "), "{reselect}");
    assert!(reselect.contains("* 0 EXISTS\r\n"), "{reselect}");
    assert!(
        !reselect.contains("VANISHED"),
        "a stale-UIDVALIDITY QRESYNC must not report VANISHED: {reselect}"
    );
    // The old incarnation's UID 1 names nothing in the new one.
    let old_uid = window(&out, "A015", "A016");
    assert!(!old_uid.contains("FETCH"), "{old_uid}");

    // A message moved into the new incarnation starts over at UID 1,
    // reported under the new UIDVALIDITY.
    assert!(
        window(&out, "A018", "A019").contains("* OK [COPYUID 2 2 1] Moved\r\n"),
        "{out}"
    );
    // A never-recreated mailbox keeps UIDVALIDITY 1.
    assert!(
        out.contains("* STATUS \"INBOX\" (UIDVALIDITY 1)\r\n"),
        "{out}"
    );
}

/// The same incarnation rule on the non-IMAP mutation paths (JMAP
/// `Mailbox/set`, the change script, Graph / Gmail folder CRUD): they
/// all land through `Fixture::mutate` / `record_transition`, which is
/// where the ledger advances. Covers recreate under a new id, a path
/// vacated by RENAME, and a recreate reusing the destroyed id at a new
/// path.
#[test]
fn mailbox_recreated_through_any_mutation_path_gets_new_uidvalidity() {
    use saehrimnir::fixture::{Mailbox, MutationDiff};

    fn mailbox(id: &str, name: &str) -> Mailbox {
        Mailbox {
            id: id.to_string(),
            account_id: "account-1".to_string(),
            name: name.to_string(),
            role: None,
            parent_id: None,
            sort_order: None,
            is_subscribed: true,
        }
    }
    fn create(fix: &mut fixture::Fixture, m: Mailbox) {
        let _ = fix.mutate(|f| {
            let mut d = MutationDiff::default();
            d.mailbox_created.push(m.id.clone());
            f.mailboxes.push(m);
            d
        });
    }
    fn destroy(fix: &mut fixture::Fixture, id: &str) {
        let _ = fix.mutate(|f| {
            f.mailboxes.retain(|m| m.id != id);
            let mut d = MutationDiff::default();
            d.mailbox_destroyed.push(id.to_string());
            d.mailbox_destroyed_accounts.push("account-1".to_string());
            d
        });
    }

    let mut fix = fixture::load(std::path::Path::new("fixtures/imap-small.toml")).unwrap();
    assert_eq!(fix.imap_uidvalidity("mbx-archive"), 1);

    // Delete + recreate under a fresh id at the same path.
    destroy(&mut fix, "mbx-archive");
    create(&mut fix, mailbox("mbx-archive-2", "Archive"));
    assert_eq!(fix.imap_uidvalidity("mbx-archive-2"), 2);

    // Rename it away; the vacated path is a recreate site too, and the
    // renamed mailbox keeps its own UIDVALIDITY.
    let _ = fix.mutate(|f| {
        f.mailboxes
            .iter_mut()
            .find(|m| m.id == "mbx-archive-2")
            .unwrap()
            .name = "Old".to_string();
        let mut d = MutationDiff::default();
        d.mailbox_updated.push("mbx-archive-2".to_string());
        d
    });
    assert_eq!(fix.imap_uidvalidity("mbx-archive-2"), 2);
    create(&mut fix, mailbox("mbx-archive-3", "archive"));
    assert_eq!(
        fix.imap_uidvalidity("mbx-archive-3"),
        3,
        "path match is case-insensitive, and above every earlier holder"
    );

    // Reusing the destroyed id at a never-used path still moves past it.
    create(&mut fix, mailbox("mbx-archive", "Elsewhere"));
    assert_eq!(fix.imap_uidvalidity("mbx-archive"), 2);

    // A first incarnation at a never-used path, and the untouched INBOX,
    // stay at 1.
    create(&mut fix, mailbox("mbx-new", "Brand New"));
    assert_eq!(fix.imap_uidvalidity("mbx-new"), 1);
    assert_eq!(fix.imap_uidvalidity("mbx-inbox"), 1);
}

// -- CONDSTORE enablement (RFC 7162 3.1) ----------------------------

/// Once any CONDSTORE-enabling command has run, every untagged FETCH a
/// STORE causes carries MODSEQ, without UNCHANGEDSINCE and without
/// QRESYNC. Each enabling form is driven on its own connection.
#[tokio::test]
async fn condstore_enabling_commands_make_store_report_modseq() {
    let enablers: [&[u8]; 5] = [
        b"A002 SELECT INBOX (CONDSTORE)\r\n",
        b"A002 ENABLE CONDSTORE\r\nA0021 SELECT INBOX\r\n",
        b"A002 STATUS INBOX (HIGHESTMODSEQ)\r\nA0021 SELECT INBOX\r\n",
        b"A002 SELECT INBOX\r\nA0021 UID FETCH 1 (UID MODSEQ)\r\n",
        b"A002 SELECT INBOX\r\nA0021 UID FETCH 1:* (FLAGS) (CHANGEDSINCE 5)\r\n",
    ];
    for enabler in enablers {
        let mut script = b"A001 LOGIN \"u\" \"p\"\r\n".to_vec();
        script.extend_from_slice(enabler);
        script.extend_from_slice(
            b"A003 UID STORE 2 +FLAGS (\\Seen)\r\n\
              A004 UID STORE 1 +FLAGS.SILENT (\\Answered)\r\n\
              A005 LOGOUT\r\n",
        );
        let out = run_with_imap_small(&script).await;
        let label = String::from_utf8_lossy(enabler);
        assert!(
            out.contains("* 2 FETCH (UID 2 FLAGS (\\Flagged \\Seen) MODSEQ (2))\r\n"),
            "{label}: {out}"
        );
        // .SILENT suppresses FLAGS but not MODSEQ.
        assert!(
            out.contains("* 1 FETCH (UID 1 MODSEQ (3))\r\n"),
            "{label}: {out}"
        );
    }
}

/// A client that never enables CONDSTORE keeps the pre-CONDSTORE wire:
/// no MODSEQ on STORE responses, and a silent STORE emits nothing.
#[tokio::test]
async fn store_without_condstore_reports_no_modseq() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 SELECT INBOX\r\n\
        A003 UID STORE 2 +FLAGS (\\Seen)\r\n\
        A004 UID STORE 1 +FLAGS.SILENT (\\Answered)\r\n\
        A005 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(
        out.contains(
            "* 2 FETCH (UID 2 FLAGS (\\Flagged \\Seen))\r\nA003 OK UID STORE completed\r\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("A003 OK UID STORE completed\r\nA004 OK UID STORE completed\r\n"),
        "{out}"
    );
    // (SELECT's `[HIGHESTMODSEQ 1]` code is always sent; no per-message
    // MODSEQ is.)
    assert!(!out.contains("MODSEQ ("), "{out}");
}

// -- Selection mode and rights (RFC 3501 6.3.2, RFC 4314 section 4) ----

/// EXAMINE opens read-only whatever the rights: every write on the
/// selection is refused with `READ-ONLY` (not NOPERM - no right is
/// missing) and nothing mutates, while COPY, which writes only its
/// target, still lands.
#[tokio::test]
async fn examine_refuses_every_write_but_copy() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 EXAMINE INBOX\r\n\
        A003 UID STORE 2 +FLAGS (\\Seen)\r\n\
        A004 UID STORE 1 +FLAGS (\\Deleted)\r\n\
        A005 UID EXPUNGE 1:*\r\n\
        A006 UID MOVE 1 \"Archive\"\r\n\
        A007 UID MOVE 1 \"INBOX\"\r\n\
        A008 UID COPY 1 \"Archive\"\r\n\
        A009 UID FETCH 1:* (UID FLAGS)\r\n\
        A010 STATUS \"Archive\" (MESSAGES)\r\n\
        A011 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(
        out.contains("* OK [PERMANENTFLAGS ()] flags writable\r\n"),
        "an EXAMINE can change no flag: {out}"
    );
    assert!(
        out.contains("A002 OK [READ-ONLY] EXAMINE completed\r\n"),
        "{out}"
    );
    for (tag, verb) in [
        ("A003", "UID STORE"),
        ("A004", "UID STORE"),
        ("A005", "UID EXPUNGE"),
        ("A006", "UID MOVE"),
        ("A007", "UID MOVE"),
    ] {
        assert!(
            out.contains(&format!(
                "{tag} NO [READ-ONLY] {verb} not permitted on a read-only (EXAMINE) selection\r\n"
            )),
            "{tag}: {out}"
        );
    }
    assert!(
        out.contains("A008 OK [COPYUID 1 1 1] UID COPY completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("* STATUS \"Archive\" (MESSAGES 1)\r\n"),
        "the copy landed in the (empty) Archive: {out}"
    );
    assert!(!out.contains("EXPUNGE\r\n* "), "nothing expunged: {out}");
    // Both messages still in INBOX with their original flags.
    assert!(
        out.contains("* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n"),
        "{out}"
    );
    assert!(
        out.contains("* 2 FETCH (UID 2 FLAGS (\\Flagged))\r\n"),
        "{out}"
    );
}

/// A personal SELECT still prints the full PERMANENTFLAGS list: the
/// owner holds every right.
#[tokio::test]
async fn personal_select_keeps_full_permanentflags() {
    let script = b"\
        A001 LOGIN \"u\" \"p\"\r\n\
        A002 SELECT INBOX\r\n\
        A003 LOGOUT\r\n";
    let out = run_with_imap_small(script).await;
    assert!(
        out.contains(
            "* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Draft \\Answered \\Deleted \\*)] flags writable\r\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("A002 OK [READ-WRITE] SELECT completed\r\n"),
        "{out}"
    );
}

/// SELECT, EXAMINE and STATUS need `r`: a `lte` grant lists (it has `l`)
/// but does not open, so a MOVE out of it can never start. A grant
/// without `l` is the converse: unlisted, but opened by name.
#[tokio::test]
async fn read_right_gates_select_examine_and_status() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 LIST \"\" \"#user/*\"\r\n\
        a3 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        a4 EXAMINE \"#user/bob@example.com/INBOX\"\r\n\
        a5 STATUS \"#user/bob@example.com/INBOX\" (MESSAGES)\r\n\
        a6 UID MOVE 1 \"#user/bob@example.com/Projects\"\r\n\
        a7 SELECT \"#user/bob@example.com/Archive\"\r\n\
        b1 SELECT \"#user/bob@example.com/INBOX\"\r\n\
        b2 UID FETCH 1 (UID)\r\n\
        b3 SELECT \"#user/bob@example.com/Archive\"\r\n\
        b4 SELECT (\r\n\
        b5 UID FETCH 1 (UID)\r\n\
        b6 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-rights.toml", script).await;
    let list = window(&out, "a1", "a2");
    assert!(list.contains("#user/bob@example.com/INBOX"), "{list}");
    assert!(list.contains("#user/bob@example.com/Projects"), "{list}");
    assert!(
        !list.contains("#user/bob@example.com/Archive"),
        "a grant without l is not listed: {list}"
    );
    for (tag, verb) in [("a3", "SELECT"), ("a4", "EXAMINE"), ("a5", "STATUS")] {
        assert!(
            out.contains(&format!(
                "{tag} NO [NOPERM] {verb} requires the read right (requires \"r\", holds \"lte\")\r\n"
            )),
            "{tag}: {out}"
        );
    }
    // Nothing was ever selected, so the MOVE cannot start.
    assert!(out.contains("a6 BAD"), "{out}");
    assert!(
        out.contains("a7 OK [READ-ONLY] SELECT completed\r\n"),
        "an r-only grant opens by name: {out}"
    );
    // A refused SELECT, and a malformed one, each close the selection
    // that was open before them (RFC 3501 6.3.1).
    assert!(out.contains("b1 NO [NOPERM]"), "{out}");
    assert!(out.contains("b2 BAD"), "selection survived a NO: {out}");
    assert!(out.contains("b3 OK"), "{out}");
    assert!(out.contains("b4 BAD"), "{out}");
    assert!(out.contains("b5 BAD"), "selection survived a BAD: {out}");
}

/// STATUS resolves the other-users namespace exactly as SELECT does and
/// reports the OWNER's counts.
#[tokio::test]
async fn status_reports_a_shared_mailbox() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 STATUS \"#user/BOB@example.com/projects\" (MESSAGES UNSEEN UIDNEXT UIDVALIDITY)\r\n\
        a3 STATUS \"#user/bob@example.com/Nope\" (MESSAGES)\r\n\
        a4 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-rights.toml", script).await;
    assert!(
        out.contains(
            "* STATUS \"#user/bob@example.com/Projects\" (MESSAGES 1 UNSEEN 1 UIDNEXT 2 UIDVALIDITY 1)\r\n"
        ),
        "{out}"
    );
    assert!(out.contains("a3 NO STATUS unknown mailbox\r\n"), "{out}");
}

/// A STORE changes the flags the rights cover and leaves the rest
/// (RFC 4314 section 4): with `s` alone, `\Seen` lands, `\Flagged` is
/// neither added nor removed, and a STORE naming only flags it may not
/// touch is refused whole.
#[tokio::test]
async fn store_applies_only_the_flags_the_rights_cover() {
    let script = b"\
        a1 LOGIN \"alice\" \"pw\"\r\n\
        a2 SELECT \"#user/bob@example.com/Projects\"\r\n\
        a3 UID STORE 1 +FLAGS (\\seen \\Answered)\r\n\
        a4 UID STORE 1 -FLAGS (\\Flagged)\r\n\
        a5 UID STORE 1 FLAGS ()\r\n\
        a6 UID STORE 1 +FLAGS (\\Recent)\r\n\
        a7 UID FETCH 1 (UID FLAGS)\r\n\
        a8 UID STORE 1 +FLAGS ($Deleted)\r\n\
        a9 LOGOUT\r\n";
    let out = run_with_fixture_path("fixtures/imap-rights.toml", script).await;
    assert!(
        out.contains("* OK [PERMANENTFLAGS (\\Seen)] flags writable\r\n"),
        "{out}"
    );
    assert!(
        out.contains("a2 OK [READ-WRITE] SELECT completed\r\n"),
        "{out}"
    );
    // Lower-case system flag name, and \Answered silently dropped.
    assert!(
        out.contains("* 1 FETCH (UID 1 FLAGS (\\Flagged \\Seen))\r\na3 OK UID STORE completed\r\n"),
        "{out}"
    );
    assert!(
        out.contains("a4 NO [NOPERM] UID STORE not permitted on the selected folder (requires one of \"w\", holds \"lrs\")\r\n"),
        "{out}"
    );
    // The replace clears \Seen (ours) and keeps \Flagged (not ours).
    assert!(
        out.contains("* 1 FETCH (UID 1 FLAGS (\\Flagged))\r\na5 OK UID STORE completed\r\n"),
        "{out}"
    );
    assert!(out.contains("a6 BAD"), "\\Recent is not storable: {out}");
    assert!(
        out.contains("* 1 FETCH (UID 1 FLAGS (\\Flagged))\r\na7 OK"),
        "{out}"
    );
    // `$Deleted` is the `\Deleted` flag in any case, so it needs `t`,
    // not the `w` a fresh keyword would.
    assert!(
        out.contains("a8 NO [NOPERM] UID STORE not permitted on the selected folder (requires one of \"t\", holds \"lrs\")\r\n"),
        "{out}"
    );
}

#[tokio::test]
async fn raw_mime_fetch_preserves_encoded_part_sections() {
    let out = run_with_fixture_path(
        "fixtures/body-raw.toml",
        b"a1 LOGIN test@example.com pass\r\na2 SELECT INBOX\r\na3 UID FETCH 1 (ENVELOPE BODYSTRUCTURE BODY.PEEK[1.1] BODY.PEEK[2] BODY.PEEK[2.MIME] BODY.PEEK[])\r\na4 LOGOUT\r\n",
    )
    .await;
    assert!(
        out.contains("\"ALTERNATIVE\" (\"BOUNDARY\" \"inner\")"),
        "{out}"
    );
    assert!(out.contains("\"MIXED\" (\"BOUNDARY\" \"outer\")"), "{out}");
    assert!(
        out.contains(
            r#"(("Alice" NIL "alice" "example.com")("Baker, Bea" NIL "bea" "example.com"))"#
        ),
        "{out}"
    );
    assert!(
        out.contains(r#"((NIL NIL "test" "example.com")(NIL NIL "second" "example.com")(NIL NIL "third" "example.com"))"#),
        "{out}"
    );
    assert!(out.contains("BODY[1.1] {12}\r\nplain=20body"), "{out}");
    assert!(out.contains("BODY[2] {4}\r\nAAH/"), "{out}");
    assert!(
        out.contains("Content-Disposition: attachment; filename=\"file.bin\"\r\nContent-Transfer-Encoding: base64\r\n\r\n"),
        "{out}"
    );
    assert!(
        out.contains(include_str!("../fixtures/body-raw.eml")),
        "{out}"
    );
}

#[tokio::test]
async fn uid_fetch_partial_mime_sections_slice_the_selected_section() {
    let out = run_with_fixture_path(
        "fixtures/body-raw.toml",
        b"\
        a1 LOGIN test@example.com pass\r\n\
        a2 SELECT INBOX\r\n\
        a3 UID FETCH 1 (BODY.PEEK[1.1]<5.3> BODY[2]<1.9> BODY.PEEK[2.MIME]<0.7> BODY[99]<3.1>)\r\n\
        a4 UID FETCH 1 (BODY.PEEK[2]<4.1>)\r\n\
        a5 LOGOUT\r\n",
    )
    .await;
    assert!(out.contains(
        "* 1 FETCH (UID 1 BODY[1.1]<5> {3}\r\n=20 BODY[2]<1> {3}\r\nAH/ BODY[2.MIME]<0> {7}\r\nContent BODY[99]<3> NIL)\r\na3 OK"
    ));
    assert!(out.contains("* 1 FETCH (UID 1 BODY[2]<4> {0}\r\n)\r\na4 OK"));
}

#[tokio::test]
async fn append_limit_and_large_eight_bit_message_round_trip() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let fix = shared_copy_fixture();
    let (server, client) = tokio::io::duplex(8192);
    let (_tx, mut rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });
    let mut client = BufReader::new(client);
    client
        .write_all(b"a LOGIN alice pw\r\nb APPEND INBOX {26214401}\r\nc NOOP\r\n")
        .await
        .unwrap();
    for expected in ["* OK ", "a OK ", "b NO [TOOBIG] ", "c OK "] {
        let mut line = String::new();
        client.read_line(&mut line).await.unwrap();
        assert!(line.starts_with(expected), "{line:?}");
        if expected == "a OK " {
            assert!(line.contains("APPENDLIMIT=26214400"), "{line:?}");
        }
    }

    // A literal mailbox name still uses text framing. The body exceeds
    // the command budget and includes data that resembles IMAP syntax.
    client.write_all(b"d APPEND {5}\r\n").await.unwrap();
    let mut line = String::new();
    client.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("+ "), "{line:?}");

    let headers = b"Subject: Eight bit\r\nContent-Type: text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: 8bit\r\n\r\n";
    let mut body = vec![0xff; (1 << 20) + 1];
    body.extend_from_slice(b"\r\nfake NOOP {123}\r\n\x80 ");
    let size = headers.len() + body.len();
    client
        .write_all(format!("INBOX {{{size}}}\r\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    client.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("+ "), "{line:?}");

    client.write_all(headers).await.unwrap();
    client.write_all(&body).await.unwrap();
    client.write_all(b"\r\n").await.unwrap();
    line.clear();
    client.read_line(&mut line).await.unwrap();
    assert_eq!(line, "d OK [APPENDUID 1 2] APPEND completed\r\n");

    let origin = headers.len() - 1;
    let script = format!(
        "e SELECT INBOX\r\nf UID FETCH 2 (RFC822.SIZE BODY.PEEK[] BODY.PEEK[TEXT] BODY.PEEK[1])\r\ng UID FETCH 2 (BODY.PEEK[]<{origin}.2>)\r\nh LOGOUT\r\n"
    );
    client.write_all(script.as_bytes()).await.unwrap();
    let mut output = Vec::new();
    client.read_to_end(&mut output).await.unwrap();
    task.await.unwrap().unwrap();

    let prefix = format!("* 2 FETCH (UID 2 RFC822.SIZE {size} BODY[] {{{size}}}\r\n");
    let start = output
        .windows(prefix.len())
        .position(|window| window == prefix.as_bytes())
        .unwrap()
        + prefix.len();
    let remaining = &output[start..];
    let remaining = remaining.strip_prefix(headers).unwrap();
    let remaining = remaining.strip_prefix(body.as_slice()).unwrap();
    let remaining = remaining
        .strip_prefix(format!(" BODY[TEXT] {{{}}}\r\n", body.len()).as_bytes())
        .unwrap();
    let remaining = remaining.strip_prefix(body.as_slice()).unwrap();
    let remaining = remaining
        .strip_prefix(format!(" BODY[1] {{{}}}\r\n", body.len()).as_bytes())
        .unwrap();
    let remaining = remaining.strip_prefix(body.as_slice()).unwrap();
    let prefix =
        format!(")\r\nf OK UID FETCH completed\r\n* 2 FETCH (UID 2 BODY[]<{origin}> {{2}}\r\n");
    let remaining = remaining.strip_prefix(prefix.as_bytes()).unwrap();
    assert!(remaining.starts_with(b"\n\xff)\r\ng OK UID FETCH completed\r\n"));
}

#[tokio::test]
async fn mailbox_responses_quote_projected_paths_in_modified_utf7() {
    let name = r#""Q\"uote\\back~2Fslash""#;
    let script = format!(
        "a1 LOGIN test@example.com p\r\na2 CREATE {name}\r\na3 LIST \"\" {name}\r\n\
         a4 STATUS {name} (UIDVALIDITY)\r\na5 MYRIGHTS {name}\r\n\
         a6 CREATE {{5}}\r\n&AOk-\r\na7 LIST \"\" *\r\na8 LOGOUT\r\n"
    );
    let out = run_with_fixture_path("fixtures/imap-small.toml", script.as_bytes()).await;
    for expected in [
        format!("* LIST () \"/\" {name}\r\n"),
        format!("* STATUS {name} (UIDVALIDITY 1)\r\n"),
        format!("* MYRIGHTS {name} lrswipkxtea\r\n"),
        "* LIST () \"/\" \"&AOk-\"\r\n".to_string(),
    ] {
        assert!(out.contains(&expected), "missing {expected:?}: {out}");
    }
}

#[tokio::test]
async fn mailbox_wire_encoding_round_trips_across_commands() {
    let name = "R&-D-&AOk-~2F&2D3eAA-";
    let other = "R&-D-&aok-~2F&2D3eAA-";
    let message = "Subject: encoded mailbox\r\n\r\nbody";
    let len = message.len();
    let script = format!(
        "a LOGIN test@example.com p\r\nb CREATE {name}\r\n\
         c LIST \"\" R&-D-*\r\nd GETACL {name}\r\ne MYRIGHTS {name}\r\n\
         f STATUS {other} (UIDVALIDITY)\r\ng APPEND {name} {{{len}}}\r\n{message}\r\n\
         h SELECT {name}\r\ni CREATE {other}\r\nj UID COPY 1 {other}\r\n\
         k UID MOVE 1 {other}\r\nl CLOSE\r\nm DELETE {name}\r\n\
         n RENAME {other} {name}\r\no STATUS {name} (UIDVALIDITY)\r\n\
         p APPEND R&D {{{len}}}\r\n{message}\r\n\
         q CREATE \"\u{e9}\"\r\nr NOOP\r\ns LOGOUT\r\n"
    );
    let out = run_with_fixture_path("fixtures/imap-small.toml", script.as_bytes()).await;
    for expected in [
        format!("* LIST () \"/\" \"{name}\"\r\n"),
        format!("* ACL \"{name}\" \"test@example.com\" lrswipkxtea\r\n"),
        format!("* MYRIGHTS \"{name}\" lrswipkxtea\r\n"),
        "f NO STATUS unknown mailbox".to_string(),
        "g OK [APPENDUID 1 1]".to_string(),
        "h OK [READ-WRITE] SELECT".to_string(),
        "i OK CREATE".to_string(),
        "j OK [COPYUID 1 1 1]".to_string(),
        "* OK [COPYUID 1 1 1] Moved".to_string(),
        "k OK [HIGHESTMODSEQ ".to_string(),
        "m OK DELETE".to_string(),
        "n OK RENAME".to_string(),
        format!("* STATUS \"{name}\" (UIDVALIDITY 2)"),
        "p BAD APPEND invalid mailbox encoding".to_string(),
        "q BAD CREATE".to_string(),
        "r OK NOOP".to_string(),
    ] {
        assert!(out.contains(&expected), "missing {expected:?}: {out}");
    }
}

#[tokio::test]
async fn rename_onto_a_vacated_path_advances_parent_and_child_uidvalidity() {
    let out = run_with_fixture_path(
        "fixtures/imap-small.toml",
        b"a1 LOGIN test@example.com p\r\n\
           a2 CREATE X\r\na3 CREATE X/Child\r\na4 RENAME X Y\r\n\
           a5 CREATE Z\r\na6 CREATE Z/Child\r\na7 RENAME Z X\r\n\
           a8 STATUS X (UIDVALIDITY)\r\na9 STATUS X/Child (UIDVALIDITY)\r\n\
           a10 STATUS Y/Child (UIDVALIDITY)\r\na11 LOGOUT\r\n",
    )
    .await;
    for expected in [
        "* STATUS \"X\" (UIDVALIDITY 2)",
        "* STATUS \"X/Child\" (UIDVALIDITY 2)",
        "* STATUS \"Y/Child\" (UIDVALIDITY 1)",
    ] {
        assert!(out.contains(expected), "missing {expected:?}: {out}");
    }
}

#[tokio::test]
async fn conflicting_literal_quirk_uses_the_first_advertised_token() {
    for (first, second, result) in [
        ("LITERAL+", "LITERAL-", "b OK [APPENDUID"),
        ("LITERAL-", "LITERAL+", "b BAD [TOOBIG]"),
    ] {
        let script = format!(
            r#"
            fixture({{ name = "conflict" }})
            account({{ id = "a", name = "u@example.org" }})
            mailbox({{ id = "in", name = "Inbox", role = "inbox" }})
            quirks({{ imap = {{ conflicting_literals = true }} }})
            imap({{ authenticated_capabilities = {{"IMAP4rev1", "{first}", "{second}"}} }})
        "#
        );
        let fix = saehrimnir::lua::load_source(&script, "@conflict").unwrap();
        let message = format!("Subject: x\r\n\r\n{}", "x".repeat(4097));
        let commands = format!(
            "a LOGIN u pw\r\nb APPEND INBOX {{{}+}}\r\n{message}\r\nc LOGOUT\r\n",
            message.len()
        );
        let out = run_with_loaded_fixture(fix, commands.as_bytes()).await;
        assert!(
            out.contains(&format!("a OK [CAPABILITY IMAP4rev1 {first} {second}]")),
            "{out}"
        );
        assert!(out.contains(result), "{out}");
        assert!(out.contains("c OK"), "{out}");
    }
}

fn imap_small() -> fixture::Fixture {
    fixture::load(std::path::Path::new("fixtures/imap-small.toml")).unwrap()
}

#[tokio::test]
async fn status_quirks_separate_lenient_input_from_missing_uidvalidity() {
    for partial in [false, true] {
        for omit in [false, true] {
            let mut fix = imap_small();
            fix.quirks.imap.partial_status = partial;
            fix.quirks.imap.omit_status_uidvalidity = omit;
            let out = run_with_loaded_fixture(
                fix,
                b"a LOGIN u p\r\nb STATUS INBOX (UIDNEXT UIDVALIDITY)\r\n\
                  c STATUS INBOX (SIZE MESSAGES HIGHESTMODSEQ) extra\r\n\
                  d STATUS INBOX (UNKNOWN)\r\ne STATUS INBOX ()\r\n\
                  f STATUS INBOX (UIDNEXT\r\ng SELECT INBOX\r\n\
                  h UID STORE 1 +FLAGS.SILENT (\\Flagged)\r\n",
            )
            .await;
            let expected = if omit {
                "UIDNEXT 3"
            } else {
                "UIDNEXT 3 UIDVALIDITY 1"
            };
            assert!(
                out.contains(&format!("* STATUS \"INBOX\" ({expected})\r\nb OK")),
                "{out}"
            );
            if partial {
                assert!(
                    out.contains("* STATUS \"INBOX\" (MESSAGES 2 HIGHESTMODSEQ 1)\r\nc OK"),
                    "{out}"
                );
                assert_eq!(out.matches("* STATUS \"INBOX\" ()").count(), 2, "{out}");
            } else {
                assert_eq!(out.matches("* STATUS ").count(), 1, "{out}");
                for tag in ["c", "d", "e"] {
                    assert!(out.contains(&format!("{tag} BAD STATUS")), "{out}");
                }
            }
            assert!(out.contains("f BAD STATUS"), "{out}");
            assert!(out.contains("* OK [UIDVALIDITY 1]"), "{out}");
            assert_eq!(out.contains("FETCH (UID 1 MODSEQ (2))"), partial, "{out}");
        }
    }
}

#[tokio::test]
async fn lenient_auth_quirks_are_separate_and_single_account_only() {
    for (login, plain) in [(false, false), (true, false), (false, true), (true, true)] {
        for (command, accepted) in [
            ("LOGIN u", login),
            ("LOGIN u p*w%", login),
            ("AUTHENTICATE PLAIN dQBw", plain), // user NUL password
            ("AUTHENTICATE PLAIN AHUA", plain), // empty password
            ("AUTHENTICATE PLAIN\r\nAHUA cA==", plain),
            ("AUTHENTICATE PLAIN !!!", false),
            ("AUTHENTICATE PLAIN *", false),
            ("AUTHENTICATE PLAIN\r\n*", false),
        ] {
            let mut fix = imap_small();
            fix.quirks.imap.lenient_login = login;
            fix.quirks.imap.lenient_plain = plain;
            let script = format!("a {command}\r\nb SELECT INBOX\r\n");
            let out = run_with_loaded_fixture(fix, script.as_bytes()).await;
            let status = if accepted { "OK" } else { "BAD" };
            for tag in ["a", "b"] {
                assert!(
                    out.contains(&format!("\r\n{tag} {status}")),
                    "{command}: {out}"
                );
            }
        }
    }

    let mut fix = imap_small();
    fix.quirks.imap.lenient_login = true;
    fix.quirks.imap.lenient_plain = true;
    let password = imap::REJECT_AUTH_PASSWORD;
    let encoded = base64_encode(format!("u\0{password}").as_bytes());
    let script =
        format!("a LOGIN u {password}\r\nb AUTHENTICATE PLAIN {encoded}\r\nc SELECT INBOX\r\n");
    let out = run_with_loaded_fixture(fix, script.as_bytes()).await;
    assert_eq!(out.matches("NO [AUTHENTICATIONFAILED]").count(), 2, "{out}");
    assert!(out.contains("c BAD SELECT"), "{out}");

    let mut fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    fix.quirks.imap.lenient_login = true;
    fix.quirks.imap.lenient_plain = true;
    let out = run_with_loaded_fixture(
        fix,
        b"a LOGIN secondary@example.com\r\nb AUTHENTICATE PLAIN dQBw\r\n\
          c LOGIN secondary@example.com pw\r\nd SELECT INBOX\r\ne UID FETCH 1 ENVELOPE\r\n",
    )
    .await;
    assert!(out.contains("a BAD LOGIN"), "{out}");
    assert!(out.contains("b BAD AUTHENTICATE"), "{out}");
    assert!(out.contains("Hello secondary"), "{out}");
}

#[tokio::test]
async fn close_without_expunge_still_deselects_and_leaves_explicit_expunge_working() {
    for enabled in [false, true] {
        let mut fix = imap_small();
        fix.quirks.imap.close_without_expunge = enabled;
        let out = run_with_loaded_fixture(
            fix,
            b"a LOGIN u p\r\nb SELECT INBOX\r\nc UID STORE 1 +FLAGS.SILENT (\\Deleted)\r\n\
              d CLOSE\r\ne UID SEARCH ALL\r\nf SELECT INBOX\r\ng UID SEARCH DELETED\r\n\
              h UID EXPUNGE 1\r\ni UID SEARCH ALL\r\n",
        )
        .await;
        assert!(
            out.contains("d OK CLOSE completed\r\ne BAD UID requires SELECT"),
            "{out}"
        );
        let after = out.split_once("e BAD").unwrap().1;
        let (count, modseq) = if enabled { (2, 2) } else { (1, 3) };
        assert!(after.contains(&format!("* {count} EXISTS")), "{out}");
        assert!(
            after.contains(&format!("[HIGHESTMODSEQ {modseq}]")),
            "{out}"
        );
        assert_eq!(after.contains("* SEARCH 1\r\ng OK"), enabled, "{out}");
        assert_eq!(after.contains("* 1 EXPUNGE"), enabled, "{out}");
        assert!(after.contains("* SEARCH 2\r\ni OK"), "{out}");
    }
}

#[tokio::test]
async fn advertised_non_sync_literals_can_fail_without_losing_the_pipeline() {
    for capability in ["LITERAL+", "LITERAL-"] {
        for enabled in [false, true] {
            let source = format!(
                r#"
                fixture({{ name = "literal" }})
                account({{ id = "a", name = "user@example.com" }})
                mailbox({{ id = "in", name = "Inbox", role = "inbox" }})
                quirks({{ imap = {{ reject_non_sync_literals = {enabled} }} }})
                imap({{ authenticated_capabilities = {{"IMAP4rev1", "{capability}"}} }})
            "#
            );
            let fix = lua::load_source(&source, "@literal").unwrap();
            // Exceed the text command budget on LITERAL+ and include
            // a command-looking line that must stay inside the payload.
            let padding = if capability == "LITERAL+" { 1 << 20 } else { 0 };
            let message = format!("Subject: x\r\n\r\nx LOGOUT\r\n{}", "x".repeat(padding));
            let script = format!(
                "a LOGIN u p\r\nb APPEND {{5+}}\r\nINBOX {{{}+}}\r\n{message}\r\n\
                 c NOOP\r\nd APPEND INBOX {{3}}\r\nabc\r\ne STATUS INBOX (MESSAGES)\r\n",
                message.len()
            );
            let out = run_with_loaded_fixture(fix, script.as_bytes()).await;
            assert!(
                out.contains(&format!("[CAPABILITY IMAP4rev1 {capability}]")),
                "{out}"
            );
            let (result, count) = if enabled { ("b BAD", 1) } else { ("b OK", 2) };
            assert!(out.contains(result), "{out}");
            assert!(
                out.contains("c OK NOOP completed\r\n+ Ready for literal data\r\nd OK"),
                "{out}"
            );
            assert!(
                out.contains(&format!("* STATUS \"INBOX\" (MESSAGES {count})\r\ne OK")),
                "{out}"
            );
        }
    }
}

#[tokio::test]
async fn omitted_header_separator_changes_literals_before_slicing_only() {
    let raw = include_str!("../fixtures/body-raw.eml");
    let headers = raw.split_once("\r\n\r\n").unwrap().0;
    let mime = raw
        .split("--outer\r\n")
        .nth(2)
        .unwrap()
        .split_once("\r\n\r\n")
        .unwrap()
        .0;
    let subject = "Subject: Multipart delivery\r\n";
    for enabled in [false, true] {
        let mut fix = fixture::load(std::path::Path::new("fixtures/body-raw.toml")).unwrap();
        fix.quirks.imap.omit_header_separator = enabled;
        let script = format!(
            "a LOGIN u p\r\nb SELECT INBOX\r\n\
             c UID FETCH 1 (RFC822.SIZE RFC822 BODY[] RFC822.HEADER BODY.PEEK[HEADER] \
             BODY[HEADER.FIELDS (SUBJECT)] BODY.PEEK[2.MIME] BODY[99.MIME] \
             BODY[HEADER.FIELDS (SUBJECT)]<{}.5> BODY[2.MIME]<{}.2>)\r\n",
            subject.len(),
            mime.len() + 2,
        );
        let out = run_with_loaded_fixture(fix, script.as_bytes()).await;
        let end = if enabled { "" } else { "\r\n" };
        let literal = |bytes: &str| format!("{{{}}}\r\n{bytes}", bytes.len());
        let header = literal(&format!("{headers}\r\n{end}"));
        let expected = format!(
            "* 1 FETCH (UID 1 RFC822.SIZE {} RFC822 {} BODY[] {} RFC822.HEADER {header} \
             BODY[HEADER] {header} BODY[HEADER.FIELDS (SUBJECT)] {} BODY[2.MIME] {} \
             BODY[99.MIME] NIL BODY[HEADER.FIELDS (SUBJECT)]<{}> {} BODY[2.MIME]<{}> {})\r\nc OK",
            raw.len(),
            literal(raw),
            literal(raw),
            literal(&format!("{subject}{end}")),
            literal(&format!("{mime}\r\n{end}")),
            subject.len(),
            literal(end),
            mime.len() + 2,
            literal(end),
        );
        assert!(out.contains(&expected), "{out}");
    }
}

#[tokio::test]
async fn rejecting_header_fields_allows_retry_with_the_whole_header() {
    for enabled in [false, true] {
        let mut fix = imap_small();
        fix.quirks.imap.reject_header_fields = enabled;
        let out = run_with_loaded_fixture(
            fix,
            b"a LOGIN u p\r\nb SELECT INBOX\r\n\
              c UID FETCH 1 (FLAGS BODY.PEEK[HEADER.FIELDS (Subject)])\r\n\
              d UID FETCH 1 BODY[HEADER.FIELDS.NOT (Date)]<0.8>\r\n\
              e UID FETCH 1 BODY.PEEK[HEADER]\r\n",
        )
        .await;
        assert_eq!(
            out.matches(" BAD UID FETCH").count(),
            if enabled { 2 } else { 0 },
            "{out}"
        );
        assert_eq!(
            out.matches("* 1 FETCH (").count(),
            if enabled { 1 } else { 3 },
            "{out}"
        );
        assert!(out.contains("BODY[HEADER] {"), "{out}");
        assert!(out.contains("Subject: Hello\r\n"), "{out}");
        assert!(
            out.ends_with("\r\n\r\n)\r\ne OK UID FETCH completed\r\n"),
            "{out}"
        );
    }
}
