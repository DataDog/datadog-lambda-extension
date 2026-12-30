//! An HTTPS server that accepts only the X25519MLKEM768 key exchange, so a handshake
//! succeeds only if the client offers it. It records the key exchange groups each
//! `ClientHello` offers, so a test can check what the client sent even when the
//! handshake fails.

use std::io::BufReader;
use std::sync::{Arc, Mutex};

use rustls::NamedGroup;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::LazyConfigAcceptor;

/// The groups offered by each `ClientHello` the server received, in arrival order.
pub type OfferedGroups = Arc<Mutex<Vec<Vec<NamedGroup>>>>;

// Test PKI shared with `src/http.rs` and `tests/proxy_tls_test.rs`: a `localhost` leaf
// signed by a private test CA.
const SERVER_CERT_PEM: &str = r"
-----BEGIN CERTIFICATE-----
MIIBvTCCAWSgAwIBAgIUOkYng/RZxQcYlMY5I+RAXzR7dSkwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRQm90dGxlY2FwIFRlc3QgQ0EwIBcNMjYwNjI1MTgzNjMwWhgP
MjEyNjA2MDExODM2MzBaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49
AgEGCCqGSM49AwEHA0IABOuKun0roY5MAEOgA3NNebQa9l56HVsNFwGJ4a5chM2T
s+vToAoyflPMZfxuS6PUv2WHrahmUH5WZKr0XaT/RIijgYkwgYYwCQYDVR0TBAIw
ADAOBgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwFAYDVR0RBA0w
C4IJbG9jYWxob3N0MB0GA1UdDgQWBBTcqKduDXHEOeUXAL6fqwAYl50VVTAfBgNV
HSMEGDAWgBSbWR21hL9RSNCmnDP+HLSZFLjINjAKBggqhkjOPQQDAgNHADBEAiAT
nwOMjOwnQoeLvZgHhNqrzlVGNqnT4FPudJTgTKrAAAIgVMw8wqk70JXLm4pEdN8/
oMUo5j7nV6S8Hd02b5hW5pM=
-----END CERTIFICATE-----
";

const SERVER_KEY_PEM: &str = r"
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgkflx4lEcI8Fafj8E
EgBejgnIKCAkaQXo+p0h3a6IsQOhRANCAATrirp9K6GOTABDoANzTXm0GvZeeh1b
DRcBieGuXITNk7Pr06AKMn5TzGX8bkuj1L9lh62oZlB+VmSq9F2k/0SI
-----END PRIVATE KEY-----
";

/// Starts the server and returns its port and the groups each client offered. Every
/// request that completes a handshake gets `200 OK`.
pub async fn spawn() -> (u16, OfferedGroups) {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    let certs = rustls_pemfile::certs(&mut BufReader::new(SERVER_CERT_PEM.as_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .expect("parse server cert");
    let key = rustls_pemfile::private_key(&mut BufReader::new(SERVER_KEY_PEM.as_bytes()))
        .expect("read server key")
        .expect("server key present");
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server tls config");
    let config = Arc::new(config);
    let offered = OfferedGroups::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let recorder = Arc::clone(&offered);
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let config = Arc::clone(&config);
            let recorder = Arc::clone(&recorder);
            tokio::spawn(async move {
                let Ok(start) =
                    LazyConfigAcceptor::new(rustls::server::Acceptor::default(), sock).await
                else {
                    return;
                };
                let groups = start
                    .client_hello()
                    .named_groups()
                    .map(<[NamedGroup]>::to_vec)
                    .unwrap_or_default();
                recorder.lock().unwrap().push(groups);
                let Ok(mut tls) = start.into_stream(config).await else {
                    return;
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tls
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (port, offered)
}
