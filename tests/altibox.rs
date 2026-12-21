#![allow(clippy::unwrap_used)]

//! Opt-in Altibox SMTP over implicit TLS and IMAP capability and LIST replies.

use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use saehrimnir::{fixture, imap, lua, shared, smtp, tls};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio_rustls::TlsConnector;

fn fixture() -> shared::FixtureHandle {
    shared::handle(fixture::load(Path::new("fixtures/altibox.toml")).unwrap())
}

async fn line<S: AsyncRead + Unpin>(io: &mut BufReader<S>) -> String {
    let mut reply = String::new();
    io.read_line(&mut reply).await.unwrap();
    reply
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(io: &mut BufReader<S>, commands: &str) {
    io.get_mut().write_all(commands.as_bytes()).await.unwrap();
}

#[test]
fn lua_protocol_settings_are_independent() {
    let source = r#"
        fixture { name = "wire" }
        account { id = "a", name = "test@example.com" }
        smtp {
            ehlo_capabilities = {},
            post_auth_ehlo = {
                commands = {"noop"}, replies = {"421 closing"}, disconnect = true
            }
        }
        imap { capabilities = {"IMAP4rev1"}, list_children = true }
    "#;
    let fixture = lua::load_source(source, "wire").unwrap();
    assert!(!fixture.smtp.implicit_tls);
    assert_eq!(fixture.smtp.ehlo_capabilities, Some(vec![]));
    let rule = fixture.smtp.post_auth_ehlo.unwrap();
    assert_eq!(rule.commands, ["NOOP"]);
    assert_eq!(rule.replies, ["421 closing"]);
    assert!(rule.disconnect);
    assert_eq!(fixture.imap.capabilities, Some(vec!["IMAP4rev1".into()]));
    assert!(fixture.imap.list_children);
    assert!(!fixture.imap.list_special_use);
}

#[tokio::test]
async fn smtp_altibox_wire() {
    let identity = tls::make_identity().unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(identity.cert_pem.as_bytes()).unwrap())
        .unwrap();
    let config =
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls_graviola::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));

    for terminal in ["NOOP", "RSET", "QUIT"] {
        let log = smtp::SubmissionLog::new();
        let (server, client) = tokio::io::duplex(8192);
        let (_shutdown, rx) = watch::channel(false);
        let acceptor = Arc::clone(&identity.acceptor);
        let task = tokio::spawn(smtp_session(server, log.clone(), acceptor, rx));
        let stream = connector
            .connect(ServerName::try_from("127.0.0.1").unwrap(), client)
            .await
            .unwrap();
        let mut io = BufReader::new(stream);
        assert_eq!(line(&mut io).await, smtp::GREETING);
        const EHLO: [&str; 10] = [
            "250-alti-v7-smtp3.altibox.no\r\n",
            "250-PIPELINING\r\n",
            "250-SIZE 52428800\r\n",
            "250-ETRN\r\n",
            "250-STARTTLS\r\n",
            "250-AUTH PLAIN LOGIN\r\n",
            "250-AUTH=PLAIN LOGIN\r\n",
            "250-ENHANCEDSTATUSCODES\r\n",
            "250-8BITMIME\r\n",
            "250 DSN\r\n",
        ];
        send(
            &mut io,
            "EHLO test\r\nNOOP\r\nAUTH PLAIN AGFsaWNlAHBhc3M=\r\nHELO test\r\nRSET\r\n",
        )
        .await;
        for expected in EHLO {
            assert_eq!(line(&mut io).await, expected);
        }
        assert_eq!(line(&mut io).await, "250 2.0.0 Ok\r\n");
        assert!(line(&mut io).await.starts_with("235 "));
        assert_eq!(line(&mut io).await, "250 alti-v7-smtp3.altibox.no\r\n");
        assert_eq!(line(&mut io).await, "250 2.0.0 Ok\r\n");
        send(&mut io, "EHLO test\r\n").await;
        for expected in EHLO {
            assert_eq!(line(&mut io).await, expected);
        }
        if terminal == "QUIT" {
            send(
                &mut io,
                "MAIL FROM:<alice@example.com>\r\nRCPT TO:<bob@example.com>\r\nDATA\r\n",
            )
            .await;
            assert!(line(&mut io).await.starts_with("250 "));
            assert!(line(&mut io).await.starts_with("250 "));
            assert!(line(&mut io).await.starts_with("354 "));
            send(&mut io, "Subject: Altibox\r\n\r\nHello\r\n.\r\nQUIT\r\n").await;
            assert_eq!(line(&mut io).await, "250 OK queued\r\n");
            assert_eq!(log.snapshot().len(), 1);
            assert!(line(&mut io).await.starts_with("221 "));
        } else {
            send(&mut io, &format!("{terminal}\r\n")).await;
            assert_eq!(line(&mut io).await, "250 2.0.0 Ok\r\n");
            assert_eq!(
                line(&mut io).await,
                "421 4.7.0 alti-v7-smtp3.altibox.no Error: too many errors\r\n"
            );
        }
        assert_eq!(line(&mut io).await, "");
        task.await.unwrap().unwrap();
    }
}

async fn smtp_session(
    server: tokio::io::DuplexStream,
    log: smtp::SubmissionLog,
    acceptor: Arc<tokio_rustls::TlsAcceptor>,
    mut rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    smtp::serve_connection(
        server,
        log,
        None,
        fixture(),
        saehrimnir::oauth::TokenStore::default(),
        Some(acceptor),
        Default::default(),
        Default::default(),
        &mut rx,
    )
    .await
}

#[tokio::test]
async fn imap_altibox_wire() {
    let (server, client) = tokio::io::duplex(8192);
    let (_shutdown, mut rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        imap::serve_connection(server, imap::Handles::new(fixture()), &mut rx).await
    });
    let mut io = BufReader::new(client);
    assert_eq!(line(&mut io).await, imap::GREETING);
    send(
        &mut io,
        "a CAPABILITY\r\nb LOGIN test@example.com password\r\nc CAPABILITY\r\n",
    )
    .await;
    assert_eq!(
        line(&mut io).await,
        "* CAPABILITY IMAP4rev1 SASL-IR LOGIN-REFERRALS ID ENABLE IDLE LITERAL+ STARTTLS AUTH=PLAIN AUTH=LOGIN\r\n"
    );
    assert!(line(&mut io).await.starts_with("a OK "));
    let login = line(&mut io).await;
    let caps = line(&mut io).await;
    let caps = caps.strip_prefix("* CAPABILITY ").unwrap().trim_end();
    assert!(caps.ends_with("SPECIAL-USE QUOTA ACL RIGHTS=texk"));
    assert_eq!(
        login,
        format!("b OK [CAPABILITY {caps}] LOGIN completed\r\n")
    );
    assert!(line(&mut io).await.starts_with("c OK "));

    for (suffix, archive_flags, child_flags, inbox_flags, sent_flags) in [
        (
            "",
            "\\HasChildren \\UnMarked",
            "\\HasNoChildren \\UnMarked",
            "\\HasNoChildren",
            "\\HasNoChildren \\Sent",
        ),
        (
            " RETURN (SPECIAL-USE)",
            "\\UnMarked",
            "\\UnMarked",
            "",
            "\\Sent",
        ),
    ] {
        send(&mut io, &format!("d LIST \"\" \"*\"{suffix}\r\n")).await;
        let mut replies = Vec::new();
        loop {
            let reply = line(&mut io).await;
            assert!(!reply.is_empty());
            if reply == "d OK LIST completed\r\n" {
                break;
            }
            assert!(reply.starts_with("* LIST "), "{reply:?}");
            replies.push(reply);
        }
        assert_eq!(replies.len(), 8);
        for (name, flags) in [
            ("Archives", archive_flags),
            ("Archives/2025", child_flags),
            ("Archives/2026", child_flags),
            ("INBOX", inbox_flags),
            ("Sent", sent_flags),
        ] {
            assert!(
                replies.contains(&format!("* LIST ({flags}) \"/\" \"{name}\"\r\n")),
                "{replies:?}"
            );
        }
    }
    drop(io);
    task.await.unwrap().unwrap();
}
