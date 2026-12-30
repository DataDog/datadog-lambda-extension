// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
// Integration tests are exempt from the production lint policy in Cargo.toml.
// Standard build only: the test relies on skip_ssl_validation, which the FIPS layer's
// reqwest clients ignore (SVLS-10367).
#![cfg(not(feature = "fips"))]
#![allow(
    unreachable_pub,
    clippy::pedantic,
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used
)]

//! After `prepare_client_provider`, the shared reqwest client and the trace client both
//! offer X25519MLKEM768 first and complete a handshake with a server that accepts only
//! that group. Each test file is its own process, so the provider installed here is not
//! shared with other tests.

#[path = "common/pq_tls_server.rs"]
mod pq_tls_server;

use std::sync::Arc;

use bottlecap::{config::Config, fips, http, traces::http_client};
use libdd_capabilities::http::HttpClientCapability;
use rustls::NamedGroup;

#[tokio::test]
async fn standard_build_offers_post_quantum_key_exchange() {
    // SAFETY: removed before the provider is built and before any other thread reads the
    // environment, so an exported opt-out cannot change what this test checks.
    unsafe { std::env::remove_var("DD_TLS_POST_QUANTUM_ENABLED") };
    fips::prepare_client_provider().expect("install provider");
    let installed = rustls::crypto::CryptoProvider::get_default().expect("provider installed");
    assert_eq!(installed.kx_groups[0].name(), NamedGroup::X25519MLKEM768);

    let (port, offered) = pq_tls_server::spawn().await;
    let url = format!("https://localhost:{port}/");

    let config = Arc::new(Config {
        skip_ssl_validation: true,
        http_protocol: Some("http1".to_string()),
        flush_timeout: 5,
        ..Config::default()
    });
    let response = http::get_client(&config)
        .get(&url)
        .send()
        .await
        .expect("shared client handshake");
    assert_eq!(response.status(), 200);

    let trace_client = http_client::create_client(None, None, true).expect("trace client");
    let request = ::http::Request::builder()
        .uri(&url)
        .body(bytes::Bytes::new())
        .expect("request");
    let response = trace_client
        .request(request)
        .await
        .expect("trace client handshake");
    assert_eq!(response.status(), 200);

    let offered = offered.lock().unwrap();
    assert_eq!(offered.len(), 2, "one ClientHello per client: {offered:?}");
    for groups in offered.iter() {
        assert_eq!(
            groups.first(),
            Some(&NamedGroup::X25519MLKEM768),
            "{groups:?}"
        );
    }
}
