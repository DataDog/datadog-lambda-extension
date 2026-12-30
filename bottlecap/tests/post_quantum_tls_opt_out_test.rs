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

//! With `DD_TLS_POST_QUANTUM_ENABLED=false`, neither the shared reqwest client nor the
//! trace client offers X25519MLKEM768, so a server that accepts only that group rejects
//! the handshake. This test sets the variable, so it lives in its own file (its own
//! process).

#[path = "common/pq_tls_server.rs"]
mod pq_tls_server;

use std::sync::Arc;

use bottlecap::{config::Config, fips, http, traces::http_client};
use libdd_capabilities::http::HttpClientCapability;
use rustls::NamedGroup;

#[test]
fn opt_out_stops_offering_post_quantum_key_exchange() {
    // SAFETY: set before the runtime starts, while this test thread is the only one
    // that reads the environment.
    unsafe { std::env::set_var("DD_TLS_POST_QUANTUM_ENABLED", "false") };
    fips::prepare_client_provider().expect("install provider");
    let installed = rustls::crypto::CryptoProvider::get_default().expect("provider installed");
    assert!(
        installed
            .kx_groups
            .iter()
            .all(|group| group.name() != NamedGroup::X25519MLKEM768),
        "installed provider still offers X25519MLKEM768"
    );

    tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(async {
            let (port, offered) = pq_tls_server::spawn().await;
            let url = format!("https://localhost:{port}/");

            let config = Arc::new(Config {
                skip_ssl_validation: true,
                http_protocol: Some("http1".to_string()),
                flush_timeout: 5,
                ..Config::default()
            });
            let err = http::get_client(&config)
                .get(&url)
                .send()
                .await
                .expect_err("shared client handshake should fail without X25519MLKEM768");
            assert!(
                !err.is_timeout(),
                "failed on a timeout, not the handshake: {err:?}"
            );

            let trace_client = http_client::create_client(None, None, true).expect("trace client");
            let request = ::http::Request::builder()
                .uri(&url)
                .body(bytes::Bytes::new())
                .expect("request");
            trace_client
                .request(request)
                .await
                .expect_err("trace client handshake should fail without X25519MLKEM768");

            // Both clients reached the server, so the failures were the handshake and
            // not a proxy or a refused connection.
            let offered = offered.lock().unwrap();
            assert_eq!(offered.len(), 2, "one ClientHello per client: {offered:?}");
            for groups in offered.iter() {
                assert!(!groups.is_empty(), "ClientHello offered no groups");
                assert!(!groups.contains(&NamedGroup::X25519MLKEM768), "{groups:?}");
            }
        });
}
