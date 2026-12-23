//! The process-wide TLS identity shared by every TLS-capable listener:
//! SMTP and IMAP (STARTTLS or implicit TLS) and the opt-in HTTPS
//! downloads port.
//!
//! Each saehrimnir process generates one fresh ephemeral self-signed
//! cert at startup and wraps it in a straumr server configuration. The
//! subject alt names cover `localhost`, `saehrimnir.test` and the IP
//! `127.0.0.1` (every listener binds `127.0.0.1`, and the harness
//! endpoint variables name that IP, so a client verifying the host
//! name against the endpoint it dialled needs the IP SAN), plus any
//! `--tls-san` names (see [`make_identity_with`]). The cert
//! is a plain self-signed leaf, not a CA: a client trusts it by adding
//! that exact cert as a root (OpenSSL / native-tls and rustls both
//! accept a self-signed leaf as an explicit trust anchor), or by
//! turning verification off. `run.rs` writes its PEM to a file before
//! the readiness sentinel, so the first case has something to load;
//! see `docs/orchestration.md`.
//!
//! [`Stream`] is the bound that lets a connection hold a boxed stream and
//! swap it to TLS mid-session, and [`accept`] performs the handshake
//! bounded by [`HANDSHAKE_TIMEOUT`] so a peer that never sends a
//! ClientHello cannot pin a connection task.

use std::sync::Arc;
use std::time::Duration;

pub use straumr_tls::tls::ServerConfig as TlsAcceptor;
use straumr_tls::{
    TlsStream,
    tls::{self, Connection, ServerPolicy, SigningKey},
    x509::{Certificate, Time, Validity},
};
use tokio::io::{AsyncRead, AsyncWrite};

/// Marker trait that combines the bounds a per-connection stream
/// needs. Lets a connection hold a `Box<dyn Stream>` so the underlying
/// type can swap from a plaintext TCP / duplex stream to a `TlsStream`
/// after STARTTLS without each handler being generic.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// How long a TLS handshake may take before the connection is dropped.
/// Bounds a peer that issues STARTTLS (or connects to the implicit-TLS
/// port) and then never sends a ClientHello, which would otherwise pin
/// a connection task forever. Wall time only gates the handshake; no
/// response byte depends on it.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The acceptor plus the public half of its certificate.
pub struct Identity {
    pub acceptor: Arc<TlsAcceptor>,
    /// PEM encoding of the self-signed certificate, for a client to
    /// install as a trust root.
    pub cert_pem: String,
}

/// One ephemeral key per process, shared by mail and HTTP. No ALPN,
/// SNI dispatch or client authentication on any of the listeners.
pub fn make_identity() -> Result<Identity, String> {
    make_identity_with(&[])
}

/// [`make_identity`] with extra DNS-name (or IP literal) subject alt
/// names on top of the defaults: `--tls-san`, which lets a client that
/// pins a real host name (a Mail Drop file host, say) be pointed at the
/// mock by a development resolve override and still verify the cert.
pub fn make_identity_with(extra_sans: &[String]) -> Result<Identity, String> {
    let mut names = vec!["localhost", "saehrimnir.test"];
    names.extend(extra_sans.iter().map(String::as_str));
    let validity = Validity::new(
        Time::utc(2024, 1, 1, 0, 0, 0),
        Time::utc(2045, 1, 1, 0, 0, 0),
    );
    let (cert, key) = Certificate::loopback_server(&validity, &names)
        .map_err(|e| format!("loopback certificate: {e:?}"))?;
    let identity = tls::Identity::new(vec![cert.to_der().to_vec()], SigningKey::Ecdsa(key))
        .map_err(|e| format!("TLS identity: {e:?}"))?;
    let config = TlsAcceptor::builder(ServerPolicy::public(), identity)
        .build()
        .map_err(|e| format!("TLS configuration: {e:?}"))?;
    Ok(Identity {
        acceptor: Arc::new(config),
        cert_pem: cert.to_pem(),
    })
}

/// Just the acceptor, for callers with no use for the certificate.
pub fn make_acceptor() -> Result<TlsAcceptor, String> {
    let id = make_identity()?;
    Ok((*id.acceptor).clone())
}

/// Run the server side of a TLS handshake over `stream`, bounded by
/// [`HANDSHAKE_TIMEOUT`].
pub async fn accept(
    acceptor: &TlsAcceptor,
    stream: Box<dyn Stream>,
) -> std::io::Result<Box<dyn Stream>> {
    let conn = Connection::server(acceptor);
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, TlsStream::new_async(stream, conn))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "TLS handshake timed out")
        })??;
    Ok(Box::new(tls))
}
