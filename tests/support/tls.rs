//! Test client trusting only the certificate published by this server.
use straumr_tls::{
    TlsStream,
    tls::{Config, Connection, RootCertStore},
};
use tokio::net::TcpStream;

pub async fn connect(pem: &str, host: &str, tcp: TcpStream) -> TlsStream<TcpStream> {
    let mut roots = RootCertStore::new();
    roots.add_pem(pem).unwrap();
    let config = Config::builder()
        .os_rng()
        .roots(roots)
        .server_name(host)
        .build()
        .unwrap();
    TlsStream::new_async(tcp, Connection::client(&config).unwrap())
        .await
        .unwrap()
}
