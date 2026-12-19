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
//! turning verification off. `run.rs` writes its PEM to a file before
//! the readiness sentinel, so the first case has something to load;
//! see `reference/orchestration.md`.
//!
//! [`Stream`] is the bound that lets a connection hold a boxed stream and
//! swap it to TLS mid-session, and [`accept`] performs the handshake
//! bounded by [`HANDSHAKE_TIMEOUT`] so a peer that never sends a
//! ClientHello cannot pin a connection task.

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

/// The certificate key: a fresh graviola P-256 ECDSA key, signing for
/// rcgen (which runs with no crypto backend of its own).
struct CertKey {
    key: graviola::signing::ecdsa::SigningKey<graviola::signing::ecdsa::P256>,
    /// The uncompressed public point (`04 || X || Y`), what rcgen
    /// expects as an EC key's `der_bytes`.
    public_point: Vec<u8>,
}

/// Length of an uncompressed P-256 point.
const P256_POINT_LEN: usize = 65;

impl CertKey {
    fn generate() -> Result<Self, String> {
        let key = graviola::signing::ecdsa::SigningKey::generate()
            .map_err(|e| format!("graviola keygen: {e:?}"))?;
        // graviola does not export the point encoder, but the SPKI DER
        // ends with the BIT STRING holding exactly that point.
        let mut buf = [0u8; 128];
        let spki = key
            .to_spki_der(&mut buf)
            .map_err(|e| format!("graviola spki: {e:?}"))?;
        let public_point = spki
            .get(spki.len().saturating_sub(P256_POINT_LEN)..)
            .filter(|p| p.len() == P256_POINT_LEN && p[0] == 0x04)
            .ok_or("graviola spki: no uncompressed P-256 point")?
            .to_vec();
        Ok(Self { key, public_point })
    }

    fn pkcs8_der(&self) -> Result<Vec<u8>, String> {
        let mut buf = [0u8; 256];
        self.key
            .to_pkcs8_der(&mut buf)
            .map(<[u8]>::to_vec)
            .map_err(|e| format!("graviola pkcs8: {e:?}"))
    }
}

impl rcgen::PublicKeyData for CertKey {
    fn der_bytes(&self) -> &[u8] {
        &self.public_point
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for CertKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut sig = [0u8; 128];
        self.key
            .sign_asn1::<graviola::hashing::Sha256>(&[msg], &mut sig)
            .map(<[u8]>::to_vec)
            .map_err(|_| rcgen::Error::RemoteKeyError)
    }
}

/// Generate the self-signed cert and wrap it in a `TlsAcceptor` on the
/// graviola crypto provider (passed explicitly; no process default is
/// installed).
pub fn make_identity() -> Result<Identity, String> {
    make_identity_with(&[])
}

/// [`make_identity`] with extra DNS-name (or IP literal) subject alt
/// names on top of the defaults: `--tls-san`, which lets a client that
/// pins a real host name (a Mail Drop file host, say) be pointed at the
/// mock by a development resolve override and still verify the cert.
pub fn make_identity_with(extra_sans: &[String]) -> Result<Identity, String> {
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
    let key = CertKey::generate()?;
    let mut params = rcgen::CertificateParams::new(subjects).map_err(|e| format!("rcgen: {e}"))?;
    // rcgen derives a serial only through its own crypto backend, which
    // is off; RFC 5280 wants a positive integer of at most 20 octets.
    let mut serial = [0u8; 16];
    graviola::random::fill(&mut serial).map_err(|e| format!("graviola random: {e:?}"))?;
    serial[0] &= 0x7f;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    let cert = params
        .self_signed(&key)
        .map_err(|e| format!("rcgen: {e}"))?;

    let cert_pem = cert.pem();
    let cert_der: CertificateDer<'static> = CertificateDer::from(cert.der().to_vec());
    let key_der: PrivateKeyDer<'static> =
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.pkcs8_der()?));

    let config = ServerConfig::builder_with_provider(Arc::new(rustls_graviola::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("rustls: {e}"))?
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
