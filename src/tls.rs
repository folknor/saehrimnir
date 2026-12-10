//! The process-wide TLS identity shared by every TLS-capable listener:
//! SMTP STARTTLS, IMAP STARTTLS, the opt-in implicit-TLS IMAP port, and
//! the opt-in HTTPS downloads port.
//!
//! Each saehrimnir process generates one fresh ephemeral self-signed
//! cert at startup and wraps it in a `tokio_rustls::TlsAcceptor`. The
//! subject alt names cover `localhost`, `saehrimnir.test` and the IP
//! `127.0.0.1` (every listener binds `127.0.0.1`, and the harness
//! endpoint variables name that IP, so a client verifying the host
//! name against the endpoint it dialled needs the IP SAN), plus any
//! `--tls-san` names (see [`make_identity_with`]). The cert
//! is a plain self-signed leaf, not a CA: a client trusts it by adding
//! that exact cert as a root (OpenSSL / native-tls and rustls both
//! accept a self-signed leaf as an explicit trust anchor), or by
//! turning verification off. `main.rs` writes its PEM to a file before
//! the readiness sentinel, so the first case has something to load;
//! see `reference/orchestration.md`.

use std::sync::Arc;
use std::time::Duration;

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsAcceptor;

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

/// Generate the self-signed cert and wrap it in a `TlsAcceptor`.
/// Installs the `ring` crypto provider as the rustls default if one is
/// not already installed.
pub fn make_identity() -> Result<Identity, String> {
    make_identity_with(&[])
}

/// [`make_identity`] with extra DNS-name (or IP literal) subject alt
/// names on top of the defaults: `--tls-san`, which lets a client that
/// pins a real host name (a Mail Drop file host, say) be pointed at the
/// mock by a development resolve override and still verify the cert.
pub fn make_identity_with(extra_sans: &[String]) -> Result<Identity, String> {
    // Idempotent: install_default returns Err if a provider is already
    // installed. We swallow that - the test suite spins many TLS
    // instances over the lifetime of one process.
    // rustls deprecated the ring provider for lacking post-quantum key
    // exchange; a loopback test mock does not need it, and switching
    // to aws-lc-rs would add a C toolchain dependency for nothing.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut subjects = vec![
        "localhost".to_string(),
        "saehrimnir.test".to_string(),
        // rcgen parses an IP literal into an IP-address SAN, not a
        // DNS name.
        "127.0.0.1".to_string(),
    ];
    for san in extra_sans {
        if !subjects.contains(san) {
            subjects.push(san.clone());
        }
    }
    let certified =
        rcgen::generate_simple_self_signed(subjects).map_err(|e| format!("rcgen: {e}"))?;

    let cert_pem = certified.cert.pem();
    let cert_der: CertificateDer<'static> = CertificateDer::from(certified.cert.der().to_vec());
    let key_der: PrivateKeyDer<'static> = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));

    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|e| format!("rustls: {e}"))?;

    Ok(Identity {
        acceptor: Arc::new(TlsAcceptor::from(Arc::new(config))),
        cert_pem,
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
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
        Ok(Ok(tls)) => Ok(Box::new(tls)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "TLS handshake timed out",
        )),
    }
}
