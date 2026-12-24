// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
// Integration tests are exempt from the production lint policy in Cargo.toml.
#![allow(
    unreachable_pub,
    clippy::pedantic,
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used
)]

//! With `DD_PROXY_HTTPS` set to a CONNECT proxy and `DD_TLS_CERT_FILE` holding the CA
//! that signed the intake's certificate, a trace, stats, and metrics reach the intake through the
//! tunnel. The handshake inside the tunnel must trust that CA, as a TLS-intercepting proxy
//! requires. Traces and stats use the trace agent's client and metrics the shared reqwest client,
//! so both TLS paths are covered. With `DD_SKIP_SSL_VALIDATION`, metrics reach an intake whose
//! certificate no trusted root signed. CI also runs these tests with the `fips` feature.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use std::io::BufReader;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use harness::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TRACES_PATH: &str = "/api/v0.2/traces";
const SKETCHES_PATH: &str = "/api/beta/sketches";
const STATS_PATH: &str = "/api/v0.2/stats";

// Test PKI shared with `src/http.rs`: a private CA that is in no public root store, and a
// `localhost` leaf it signed. See the comment on these constants there to regenerate.
const CA_PEM: &str = r"
-----BEGIN CERTIFICATE-----
MIIBnzCCAUWgAwIBAgIUf5l+dmNjL/xU10EM0qk4Iseh3nQwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRQm90dGxlY2FwIFRlc3QgQ0EwIBcNMjYwNjI1MTgzNjMwWhgP
MjEyNjA2MDExODM2MzBaMBwxGjAYBgNVBAMMEUJvdHRsZWNhcCBUZXN0IENBMFkw
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEK9O0WnLz1pRAD3RZzYzsCf8vEieLLwnV
D8RNYJBaEBZBJbE+4snr+0vhVm2mGtIojZTJ0bc5Z98JHpZ57LBpwqNjMGEwHQYD
VR0OBBYEFJtZHbWEv1FI0KacM/4ctJkUuMg2MB8GA1UdIwQYMBaAFJtZHbWEv1FI
0KacM/4ctJkUuMg2MA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMAoG
CCqGSM49BAMCA0gAMEUCIQDFLc+zjel9LGmytihROgErrPc6WDxmziypva+k2cSN
CAIgYb1nsDag2/bwlzf4OOcYvqU9xNRdXMarkRxn4o5rPR4=
-----END CERTIFICATE-----
";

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

/// Install the same provider as the extension before the harness builds its clients.
fn install_crypto_provider() {
    // A second install returns an error in FIPS mode; the provider is already installed.
    let _ = bottlecap::fips::prepare_client_provider();
}

/// An HTTPS endpoint presenting the private-CA leaf for `localhost`. It decrypts and
/// relays to `intake`, the plain-HTTP fault intake, which records and decodes the
/// requests. Returns the port and the first request line of every connection, read after
/// the TLS handshake, so a test can check the request target the client serialized
/// inside the tunnel.
async fn tls_front(intake: SocketAddr) -> (u16, Arc<Mutex<Vec<String>>>) {
    let certs = rustls_pemfile::certs(&mut BufReader::new(SERVER_CERT_PEM.as_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .expect("parse server cert");
    let key = rustls_pemfile::private_key(&mut BufReader::new(SERVER_KEY_PEM.as_bytes()))
        .expect("read server key")
        .expect("server key present");
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server tls config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tls front");
    let port = listener.local_addr().expect("addr").port();
    let request_lines = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&request_lines);
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let Ok(mut plain) = TcpStream::connect(intake).await else {
                    return;
                };
                // Read until the request line is complete: a single read can return a partial
                // line. Read errors and early closes are recorded so the test reports them.
                let mut first = Vec::new();
                let mut chunk = [0u8; 4096];
                while !first.windows(2).any(|w| w == b"\r\n") {
                    match tls.read(&mut chunk).await {
                        Ok(0) => {
                            recorded
                                .lock()
                                .expect("lines lock")
                                .push("<closed before the request line>".to_string());
                            return;
                        }
                        Ok(n) => first.extend_from_slice(&chunk[..n]),
                        Err(e) => {
                            recorded
                                .lock()
                                .expect("lines lock")
                                .push(format!("<read error: {e}>"));
                            return;
                        }
                    }
                }
                if let Some(line) = String::from_utf8_lossy(&first).lines().next() {
                    recorded.lock().expect("lines lock").push(line.to_string());
                }
                if plain.write_all(&first).await.is_err() {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut plain).await;
            });
        }
    });
    (port, request_lines)
}

/// A CONNECT proxy that tunnels only to `127.0.0.1:allowed_port` and answers `403` to any
/// other target, so no request leaves the machine. It never terminates TLS: the client
/// verifies the destination's certificate inside the tunnel.
struct ConnectProxy {
    port: u16,
    /// The `host:port` of every CONNECT it received.
    targets: Arc<Mutex<Vec<String>>>,
}

async fn connect_proxy(allowed_port: u16) -> ConnectProxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let port = listener.local_addr().expect("addr").port();
    let targets = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&targets);
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                return;
            };
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match client.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let mut first = head.lines().next().unwrap_or_default().split_whitespace();
                if first.next() != Some("CONNECT") {
                    return;
                }
                let target = first.next().unwrap_or_default().to_string();
                seen.lock().expect("targets lock").push(target.clone());
                let upstream = if target.rsplit(':').next() == Some(&allowed_port.to_string()) {
                    TcpStream::connect(("127.0.0.1", allowed_port)).await.ok()
                } else {
                    None
                };
                let Some(mut upstream) = upstream else {
                    let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
                    return;
                };
                if client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .is_ok()
                {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
            });
        }
    });
    ConnectProxy { port, targets }
}

/// A trace and metrics flushed at the end of an invocation reach an HTTPS intake whose
/// certificate a private CA signed, through `DD_PROXY_HTTPS`, when `DD_TLS_CERT_FILE` names
/// that CA.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn trace_and_metrics_reach_private_ca_intake_through_connect_proxy() {
    const TRACE_ID: u64 = 7;
    install_crypto_provider();
    let s = Scenario::start(FaultMode::Ok).await;
    let (front, request_lines) = tls_front(s.intake.addr).await;
    let proxy = connect_proxy(front).await;
    let ca_dir = tempfile::tempdir().expect("tempdir");
    let ca_path = ca_dir.path().join("ca.pem");
    std::fs::write(&ca_path, CA_PEM).expect("write ca");

    let mut bc = s
        .bottlecap()
        .env("DD_APM_DD_URL", &format!("https://localhost:{front}"))
        .env("DD_DD_URL", &format!("https://localhost:{front}"))
        .env("DD_URL", &format!("https://localhost:{front}"))
        .env(
            "DD_PROXY_HTTPS",
            &format!("http://127.0.0.1:{}", proxy.port),
        )
        .env("DD_TLS_CERT_FILE", ca_path.to_str().expect("utf8 path"))
        .spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    let status = post_trace(msgpack_trace(TRACE_ID, 0), STARTUP_BUDGET)
        .await
        .unwrap();
    assert_eq!(
        status,
        200,
        "the trace agent refused the trace. {}",
        bc.log_tail(40)
    );
    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();

    let delivered = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(TRACES_PATH)
                    && r.status == 202
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.trace_ids().is_ok_and(|ids| ids.contains(&TRACE_ID))
            },
            deadline,
        )
        .await;
    let metrics_delivered = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(SKETCHES_PATH)
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.metric_names()
                        .is_ok_and(|names| names.iter().any(|n| n == INVOCATIONS_METRIC))
            },
            deadline,
        )
        .await;
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let targets = proxy.targets.lock().unwrap().clone();
    let request_lines = request_lines.lock().unwrap().clone();
    s.shutdown_cleanly(&mut bc).await;

    // Inside the CONNECT tunnel the request target must be origin-form (`POST /path`), not
    // absolute-form (`POST https://host/path`), which is meant for talking to a proxy. Check
    // the bytes written to the wire, not the URI handed to the request builder.
    let trace_lines: Vec<&String> = request_lines
        .iter()
        .filter(|l| l.contains(TRACES_PATH))
        .collect();
    assert!(
        !trace_lines.is_empty(),
        "no trace request line was seen inside the tunnel. Lines: {request_lines:?}"
    );
    for line in &trace_lines {
        assert_eq!(
            line.as_str(),
            format!("POST {TRACES_PATH} HTTP/1.1"),
            "trace request inside the CONNECT tunnel must use origin-form, not absolute-form"
        );
    }

    assert!(
        delivered,
        "the trace did not reach the private-CA intake through the proxy. CONNECTs: {targets:?}\nIntake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    assert!(
        metrics_delivered,
        "{INVOCATIONS_METRIC} did not reach the private-CA intake through the proxy. CONNECTs: {targets:?}\nIntake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    // Only connections through the TLS front are recorded, so this shows the metrics went
    // over the private-CA handshake and not to a plain-HTTP intake.
    assert!(
        request_lines.iter().any(|l| l.contains(SKETCHES_PATH)),
        "no metrics request line was seen inside the tunnel. Lines: {request_lines:?}"
    );
    assert!(
        targets.contains(&format!("localhost:{front}")),
        "the trace did not go through the proxy. CONNECTs: {targets:?}"
    );
    assert!(
        released,
        "/next was not called by the invoke deadline. {}",
        bc.log_tail(40)
    );
}

/// With `DD_SKIP_SSL_VALIDATION`, metrics reach an HTTPS intake whose certificate no trusted
/// root signed, and `DD_TLS_CERT_FILE` is not read. The cert file is valid PEM holding
/// invalid DER: loading it would fail the client build and fall back to a client that
/// validates certificates, which rejects the intake.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn metrics_reach_untrusted_intake_with_skip_ssl_validation() {
    install_crypto_provider();
    let s = Scenario::start(FaultMode::Ok).await;
    let (front, request_lines) = tls_front(s.intake.addr).await;
    // The harness points DD_PROXY_HTTPS at a closed port so https never reaches the network;
    // this proxy tunnels only to the front.
    let proxy = connect_proxy(front).await;
    let cert_dir = tempfile::tempdir().expect("tempdir");
    let bad_cert_path = cert_dir.path().join("bad.pem");
    std::fs::write(
        &bad_cert_path,
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .expect("write bad cert");

    let mut bc = s
        .bottlecap()
        .env("DD_DD_URL", &format!("https://localhost:{front}"))
        .env("DD_URL", &format!("https://localhost:{front}"))
        .env(
            "DD_PROXY_HTTPS",
            &format!("http://127.0.0.1:{}", proxy.port),
        )
        .env("DD_SKIP_SSL_VALIDATION", "true")
        .env(
            "DD_TLS_CERT_FILE",
            bad_cert_path.to_str().expect("utf8 path"),
        )
        .spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();

    let metrics_delivered = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(SKETCHES_PATH)
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.metric_names()
                        .is_ok_and(|names| names.iter().any(|n| n == INVOCATIONS_METRIC))
            },
            deadline,
        )
        .await;
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let request_lines = request_lines.lock().unwrap().clone();
    s.shutdown_cleanly(&mut bc).await;

    assert!(
        metrics_delivered,
        "{INVOCATIONS_METRIC} did not reach the untrusted intake. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    // Only connections through the TLS front are recorded, so this shows the metrics went
    // over a handshake with the untrusted certificate.
    assert!(
        request_lines.iter().any(|l| l.contains(SKETCHES_PATH)),
        "no metrics request line was seen after the TLS handshake. Lines: {request_lines:?}"
    );
    assert!(
        released,
        "/next was not called by the invoke deadline. {}",
        bc.log_tail(40)
    );
}

/// Trace stats reach a private-CA HTTPS intake through `DD_PROXY_HTTPS` when
/// `DD_TLS_CERT_FILE` names that CA, using origin-form inside the CONNECT tunnel.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn stats_reach_private_ca_intake_through_connect_proxy() {
    install_crypto_provider();
    let s = Scenario::start(FaultMode::Ok).await;
    let (front, request_lines) = tls_front(s.intake.addr).await;
    let proxy = connect_proxy(front).await;
    let cert_dir = tempfile::tempdir().expect("tempdir");
    let ca_path = cert_dir.path().join("ca.pem");
    std::fs::write(&ca_path, CA_PEM).expect("write CA");

    let mut bc = s
        .bottlecap()
        .env("DD_APM_DD_URL", &format!("https://localhost:{front}"))
        .env(
            "DD_PROXY_HTTPS",
            &format!("http://127.0.0.1:{}", proxy.port),
        )
        .env("DD_TLS_CERT_FILE", ca_path.to_str().expect("utf8 path"))
        .env("DD_LAMBDA_EXTENSION_COMPUTE_STATS", "true")
        .spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    // Load-bearing for `tls_front`, which records only the first request line per TLS
    // connection: priority 0 with cold_start = false keeps TraceFlusher from opening a
    // keep-alive connection on trace_http_client before POST /api/v0.2/stats.
    let mut traces = fixtures::traces::make_traces_at(fixtures::traces::now_ns(), 1, 1, false);
    traces[0][0]
        .metrics
        .insert("_sampling_priority_v1".to_string(), 0.0);
    let status = post_trace(fixtures::traces::v04_msgpack(&traces), STARTUP_BUDGET)
        .await
        .unwrap();
    assert_eq!(status, 200, "trace agent must accept the trace");

    deliver_start(&s.api, "req-1", false).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    let released = s.api.wait_for_next_calls(2, deadline).await;

    // End-of-invocation flush holds back the active 10-second concentrator
    // bucket; SHUTDOWN calls flush_blocking_final(force_flush = true).
    s.shutdown_cleanly(&mut bc).await;

    let targets = proxy.targets.lock().unwrap().clone();
    let request_lines = request_lines.lock().unwrap().clone();

    assert!(
        released,
        "/next was not called by the invoke deadline. {}",
        bc.log_tail(40)
    );
    assert!(
        s.intake.requests_to(STATS_PATH).iter().any(|r| {
            r.method == "POST"
                && r.path == STATS_PATH
                && r.status == 202
                && r.api_key() == Some(TEST_API_KEY)
                && !r.body.is_empty()
        }),
        "trace stats did not reach the private-CA intake through the proxy. CONNECTs: {targets:?}\nIntake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    let stats_lines: Vec<&String> = request_lines
        .iter()
        .filter(|l| l.contains(STATS_PATH))
        .collect();
    assert!(
        !stats_lines.is_empty(),
        "no stats request line was seen inside the tunnel. Lines: {request_lines:?}"
    );
    for line in &stats_lines {
        assert_eq!(
            line.as_str(),
            format!("POST {STATS_PATH} HTTP/1.1"),
            "stats request inside the CONNECT tunnel must use origin-form, not absolute-form"
        );
    }
    assert!(
        targets.contains(&format!("localhost:{front}")),
        "stats did not go through the proxy. CONNECTs: {targets:?}"
    );
}
