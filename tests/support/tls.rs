//! Test client trusting only the certificate published by this server.
use straumr_tls::{
    TlsStream,
    tls::{ClientConfig, ClientPolicy, Connection, RootCertStore},
};
use tokio::io::{AsyncRead, AsyncWrite};

pub async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
    pem: &str,
    host: &str,
    stream: S,
) -> TlsStream<S> {
    let mut roots = RootCertStore::new();
    roots.add_pem(pem).unwrap();
    let config = ClientConfig::builder(ClientPolicy::public())
        .roots(roots)
        .server_name(host)
        .build()
        .unwrap();
    TlsStream::new_async(stream, Connection::client(&config).unwrap())
        .await
        .unwrap()
}
