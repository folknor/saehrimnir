#![allow(clippy::unwrap_used)]

//! `[smtp] file_sent`: an accepted submission filed byte for byte into
//! the submitting account's Sent mailbox, against
//! `fixtures/smtp-file-sent.toml`.
//!
//! An accepted submission is served byte for byte over IMAP; a recorded
//! drop is filed and an unrecorded one is not; nothing is filed for a
//! refused reply, an unauthenticated connection, an account without
//! Sent, or the default (off).

use base64::Engine as _;
use saehrimnir::fixture::Role;
use saehrimnir::shared::FixtureHandle;
use saehrimnir::smtp::{self, SubmissionLog};
use saehrimnir::{imap, lua};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

fn load(path: &str) -> FixtureHandle {
    saehrimnir::shared::handle(saehrimnir::fixture::load(std::path::Path::new(path)).unwrap())
}

fn auth_plain(user: &str) -> String {
    let b = base64::engine::general_purpose::STANDARD.encode(format!("\0{user}\0pw"));
    format!("AUTH PLAIN {b}\r\n")
}

fn submit(auth: Option<&str>, message_id: &str) -> Vec<u8> {
    let mut s = String::from("EHLO me\r\n");
    if let Some(user) = auth {
        s.push_str(&auth_plain(user));
    }
    s.push_str(&format!(
        "MAIL FROM:<alice@example.com>\r\n\
         RCPT TO:<carol@example.com>\r\n\
         DATA\r\n\
         From: Alice <alice@example.com>\r\n\
         To: carol@example.com\r\n\
         Subject: Re: Hello\r\n\
         Message-ID: <{message_id}>\r\n\
         In-Reply-To: <email-001@example.com>\r\n\
         References: <email-001@example.com>\r\n\
         \r\n\
         ..dot-stuffed line\r\n\
         body\r\n\
         .\r\n\
         QUIT\r\n"
    ));
    s.into_bytes()
}

async fn run_smtp(
    fix: FixtureHandle,
    dispatcher: Option<&str>,
    script: Vec<u8>,
) -> (String, SubmissionLog) {
    let log = SubmissionLog::new();
    let log_clone = log.clone();
    let dispatcher =
        dispatcher.map(|s| Arc::new(lua::load_source_with_dispatcher(s, "@cb").unwrap().1));
    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        smtp::serve_connection(
            server,
            log_clone,
            dispatcher,
            fix,
            saehrimnir::oauth::TokenStore::default(),
            None,
            saehrimnir::request_log::RequestLog::default(),
            saehrimnir::latency::LatencyKnob::default(),
            &mut rx,
        )
        .await
    });
    client.write_all(&script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    (String::from_utf8(buf).unwrap(), log)
}

async fn run_imap(fix: FixtureHandle, script: &[u8]) -> String {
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

fn sent_ids(fix: &FixtureHandle, account: &str) -> Vec<String> {
    let f = fix.read().unwrap();
    let sent: Vec<String> = f
        .mailboxes_for(account)
        .filter(|m| m.role == Some(Role::Sent))
        .map(|m| m.id.clone())
        .collect();
    f.emails_for(account)
        .filter(|e| e.mailbox_ids.iter().any(|m| sent.contains(m)))
        .map(|e| e.id.clone())
        .collect()
}

#[test]
fn file_sent_defaults_off_and_parses_in_both_formats() {
    assert!(
        !load("fixtures/jmap-small.toml")
            .read()
            .unwrap()
            .smtp
            .file_sent
    );
    assert!(
        load("fixtures/smtp-file-sent.toml")
            .read()
            .unwrap()
            .smtp
            .file_sent
    );
    let (fix, _) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "s" })
        account({ id = "a", name = "a@b" })
        smtp({ file_sent = true })
        "#,
        "@s",
    )
    .unwrap();
    assert!(fix.smtp.file_sent);
    let twice = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "s" })
        account({ id = "a", name = "a@b" })
        smtp({ file_sent = true })
        smtp({ file_sent = false })
        "#,
        "@s",
    );
    assert!(twice.is_err());
}

#[tokio::test]
async fn accepted_submission_is_filed_into_sent_byte_for_byte() {
    let fix = load("fixtures/smtp-file-sent.toml");
    let state_before = fix.read().unwrap().state_for("account-1").to_string();
    let (out, log) = run_smtp(
        Arc::clone(&fix),
        None,
        submit(Some("alice@example.com"), "sent-1@example.com"),
    )
    .await;
    assert!(out.contains("250 OK queued"), "{out:?}");
    let snap = log.snapshot();
    assert_eq!(snap.len(), 1);
    let filed = snap[0].sent_email_id.clone().expect("filed into Sent");
    assert_eq!(sent_ids(&fix, "account-1"), vec![filed.clone()]);
    {
        let f = fix.read().unwrap();
        assert_ne!(f.state_for("account-1"), state_before, "one transition");
        let e = f.emails.iter().find(|e| e.id == filed).unwrap();
        assert_eq!(e.keywords, vec!["$seen".to_string()]);
        // Server threading joins the reply to the message it answers.
        assert_eq!(e.thread_id, "email-001");
    }

    // Another protocol reads exactly the submitted octets.
    let raw = String::from_utf8(snap[0].data.clone()).unwrap();
    assert!(raw.contains("\r\n.dot-stuffed line\r\n"));
    let imap = run_imap(
        fix,
        b"a1 LOGIN \"alice@example.com\" \"pw\"\r\n\
          a2 SELECT \"Sent\"\r\n\
          a3 UID FETCH 1 (FLAGS BODY.PEEK[])\r\n\
          a4 LOGOUT\r\n",
    )
    .await;
    assert!(imap.contains("\\Seen"), "{imap}");
    assert!(
        imap.contains(&format!("BODY[] {{{}}}\r\n{raw}", raw.len())),
        "{imap}"
    );
}

#[tokio::test]
async fn recorded_drop_is_filed_and_unrecorded_one_is_not() {
    for (record, filed) in [(true, 1), (false, 0)] {
        let fix = load("fixtures/smtp-file-sent.toml");
        let scenario = format!(
            r#"
            fixture({{ name = "cb" }})
            account({{ id = "a", name = "a@b" }})
            on("smtp", "DATA_END", function(req)
                return {{ action = "drop", record = {record} }}
            end)
            "#
        );
        let (_, log) = run_smtp(
            Arc::clone(&fix),
            Some(&scenario),
            submit(Some("alice@example.com"), "drop@example.com"),
        )
        .await;
        assert_eq!(log.snapshot().len(), filed);
        assert_eq!(
            sent_ids(&fix, "account-1").len(),
            filed,
            "record = {record}"
        );
    }
}

#[tokio::test]
async fn refused_reply_files_nothing() {
    let fix = load("fixtures/smtp-file-sent.toml");
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "a", name = "a@b" })
        on("smtp", "DATA_END", function(req)
            return { status = "554", message = "rejected" }
        end)
    "#;
    let (out, log) = run_smtp(
        Arc::clone(&fix),
        Some(scenario),
        submit(Some("alice@example.com"), "x@example.com"),
    )
    .await;
    assert!(out.contains("554 rejected"), "{out:?}");
    assert!(log.snapshot().is_empty());
    assert!(sent_ids(&fix, "account-1").is_empty());
}

#[tokio::test]
async fn unauthenticated_or_sentless_submissions_are_not_filed() {
    let fix = load("fixtures/smtp-file-sent.toml");
    let before = fix.read().unwrap().emails.len();
    let (_, log) = run_smtp(Arc::clone(&fix), None, submit(None, "anon@example.com")).await;
    assert_eq!(log.snapshot()[0].sent_email_id, None);
    let (_, log) = run_smtp(
        Arc::clone(&fix),
        None,
        submit(Some("bob@example.com"), "bob@example.com"),
    )
    .await;
    let snap = log.snapshot();
    assert_eq!(snap[0].account_id, "account-2");
    assert_eq!(snap[0].sent_email_id, None);
    assert_eq!(fix.read().unwrap().emails.len(), before);
}

#[tokio::test]
async fn default_fixture_files_nothing() {
    let fix = load("fixtures/jmap-small.toml");
    let before = fix.read().unwrap().emails.len();
    let (_, log) = run_smtp(
        Arc::clone(&fix),
        None,
        submit(Some("test@example.com"), "d@example.com"),
    )
    .await;
    assert_eq!(log.snapshot()[0].sent_email_id, None);
    assert_eq!(fix.read().unwrap().emails.len(), before);
}
