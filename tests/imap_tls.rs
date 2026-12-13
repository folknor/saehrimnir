#![allow(clippy::unwrap_used)]

//! IMAP over TLS, both shapes, over real TCP through `imap::serve`:
//! STARTTLS on the plain listener and the implicit-TLS listener. The
//! client verifies the server certificate for real, trusting only the
//! PEM `tls::make_identity` publishes and checking it against the IP
//! `127.0.0.1` the harness endpoints name, so these tests also pin
//! that the published cert is what a consumer needs to trust.

use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use saehrimnir::{fixture, imap, tls};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;

struct Server {
    addr: std::net::SocketAddr,
    connector: TlsConnector,
    _shutdown: watch::Sender<bool>,
}

async fn start(transport: imap::Transport) -> Server {
    let identity = tls::make_identity().unwrap();
    let fix = saehrimnir::shared::handle(
        fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap(),
    );
    let handles = imap::Handles {
        tls: Some(Arc::clone(&identity.acceptor)),
        ..imap::Handles::new(fix)
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    tokio::spawn(imap::serve(listener, handles, transport, rx));

    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(identity.cert_pem.as_bytes()).unwrap())
        .unwrap();
    let config =
        ClientConfig::builder_with_provider(std::sync::Arc::new(rustls_graviola::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
        .with_no_client_auth();
    Server {
        addr,
        connector: TlsConnector::from(Arc::new(config)),
        _shutdown: tx,
    }
}

fn server_name() -> ServerName<'static> {
    ServerName::try_from("127.0.0.1").unwrap()
}

async fn line<S: AsyncRead + Unpin>(r: &mut BufReader<S>) -> String {
    let mut s = String::new();
    r.read_line(&mut s).await.unwrap();
    s
}

/// Send `cmd` and collect lines through the one starting with `tag `.
async fn command<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut BufReader<S>,
    tag: &str,
    cmd: &str,
) -> Vec<String> {
    io.get_mut()
        .write_all(format!("{tag} {cmd}\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = Vec::new();
    loop {
        let l = line(io).await;
        assert!(!l.is_empty(), "connection closed before {tag} completed");
        let done = l.starts_with(&format!("{tag} "));
        out.push(l);
        if done {
            return out;
        }
    }
}

#[tokio::test]
async fn starttls_upgrades_the_plain_listener() {
    let srv = start(imap::Transport::Plain).await;
    let mut plain = BufReader::new(TcpStream::connect(srv.addr).await.unwrap());
    assert_eq!(line(&mut plain).await, imap::GREETING);

    let caps = command(&mut plain, "a1", "CAPABILITY").await;
    assert_eq!(
        caps[0],
        format!("* CAPABILITY {} STARTTLS\r\n", imap::CAPABILITIES)
    );

    let r = command(&mut plain, "a2", "STARTTLS").await;
    assert_eq!(r, vec!["a2 OK Begin TLS negotiation now\r\n".to_string()]);
    assert!(plain.buffer().is_empty());

    let tls = srv
        .connector
        .connect(server_name(), plain.into_inner())
        .await
        .unwrap();
    let mut tls = BufReader::new(tls);

    // Encrypted now: STARTTLS is no longer on offer and is refused.
    let caps = command(&mut tls, "b1", "CAPABILITY").await;
    assert_eq!(caps[0], format!("* CAPABILITY {}\r\n", imap::CAPABILITIES));
    let r = command(&mut tls, "b2", "STARTTLS").await;
    assert_eq!(r, vec!["b2 BAD TLS already active\r\n".to_string()]);

    let r = command(&mut tls, "b3", "LOGIN alice@example.com pw").await;
    assert!(r.last().unwrap().starts_with("b3 OK"), "{r:?}");
    let r = command(&mut tls, "b4", "SELECT INBOX").await;
    assert!(r.last().unwrap().starts_with("b4 OK"), "{r:?}");
}

#[tokio::test]
async fn starttls_after_login_is_refused() {
    let srv = start(imap::Transport::Plain).await;
    let mut plain = BufReader::new(TcpStream::connect(srv.addr).await.unwrap());
    line(&mut plain).await;
    command(&mut plain, "a1", "LOGIN alice@example.com pw").await;
    let caps = command(&mut plain, "a2", "CAPABILITY").await;
    assert!(!caps[0].contains("STARTTLS"), "{caps:?}");
    let r = command(&mut plain, "a3", "STARTTLS").await;
    assert_eq!(
        r,
        vec!["a3 BAD STARTTLS only before authentication\r\n".to_string()]
    );
}

/// Bytes pipelined behind STARTTLS must never be served as a command.
/// When they are already in the server's read buffer it says BYE
/// instead of upgrading; if TCP happened to deliver them after the
/// STARTTLS line was consumed, the server upgrades and the plaintext
/// bytes then fail the handshake. Either way the pipelined LOGIN gets
/// no reply and the connection closes.
#[tokio::test]
async fn starttls_with_pipelined_bytes_closes() {
    let srv = start(imap::Transport::Plain).await;
    let mut plain = BufReader::new(TcpStream::connect(srv.addr).await.unwrap());
    line(&mut plain).await;
    plain
        .get_mut()
        .write_all(b"a1 STARTTLS\r\na2 LOGIN x y\r\n")
        .await
        .unwrap();
    let mut rest = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut plain, &mut rest)
        .await
        .unwrap_or_default();
    let rest = String::from_utf8_lossy(&rest);
    assert!(
        rest == "* BYE data pipelined after STARTTLS\r\n"
            || rest.starts_with("a1 OK Begin TLS negotiation now\r\n"),
        "{rest:?}"
    );
    assert!(!rest.contains("a2 "), "{rest:?}");
}

#[tokio::test]
async fn implicit_tls_handshakes_before_the_greeting() {
    let srv = start(imap::Transport::ImplicitTls).await;
    let tcp = TcpStream::connect(srv.addr).await.unwrap();
    let tls = srv.connector.connect(server_name(), tcp).await.unwrap();
    let mut tls = BufReader::new(tls);
    assert_eq!(line(&mut tls).await, imap::GREETING);
    let caps = command(&mut tls, "a1", "CAPABILITY").await;
    assert_eq!(caps[0], format!("* CAPABILITY {}\r\n", imap::CAPABILITIES));
    let r = command(&mut tls, "a2", "STARTTLS").await;
    assert_eq!(r, vec!["a2 BAD TLS already active\r\n".to_string()]);
    let r = command(&mut tls, "a3", "LOGIN alice@example.com pw").await;
    assert!(r.last().unwrap().starts_with("a3 OK"), "{r:?}");
}
