// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
// Integration tests are exempt from the production lint policy in Cargo.toml.
#![cfg(not(feature = "fips"))]
#![allow(
    unreachable_pub,
    clippy::pedantic,
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used
)]

//! A trace client built on the default connector (no `skip_ssl_validation`, no
//! `DD_TLS_CERT_FILE`) before anything installs a crypto provider still offers
//! X25519MLKEM768 first. Without that, libdatadog's connector installs ring, which has no
//! ML-KEM. This test must not call `prepare_client_provider`, so it lives in its own file
//! (its own process).

#[path = "common/pq_tls_server.rs"]
mod pq_tls_server;

use bottlecap::traces::http_client;
use libdd_capabilities::http::HttpClientCapability;
use rustls::NamedGroup;

#[tokio::test]
async fn trace_client_default_connector_offers_post_quantum_key_exchange() {
    // SAFETY: removed before the provider is built and before any other thread reads the
    // environment, so an exported opt-out cannot change what this test checks.
    unsafe { std::env::remove_var("DD_TLS_POST_QUANTUM_ENABLED") };
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "this test checks what the trace client installs on its own"
    );

    let (port, offered) = pq_tls_server::spawn().await;
    let trace_client = http_client::create_client(None, None, false).expect("trace client");
    let request = ::http::Request::builder()
        .uri(format!("https://localhost:{port}/"))
        .body(bytes::Bytes::new())
        .expect("request");
    // The server's leaf is signed by a private CA that the public roots do not trust, so
    // the default path must still reject it: installing the provider does not change
    // certificate validation.
    let err = trace_client
        .request(request)
        .await
        .expect_err("untrusted CA must be rejected");
    assert!(
        format!("{err:?}").contains("UnknownIssuer"),
        "expected a certificate error, got {err:?}"
    );

    let installed = rustls::crypto::CryptoProvider::get_default().expect("provider installed");
    assert_eq!(installed.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
    let offered = offered.lock().unwrap();
    assert_eq!(offered.len(), 1, "one ClientHello: {offered:?}");
    assert_eq!(
        offered[0].first(),
        Some(&NamedGroup::X25519MLKEM768),
        "{:?}",
        offered[0]
    );
}
