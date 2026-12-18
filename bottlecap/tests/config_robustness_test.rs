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

//! T5. Configuration fields get a value of the wrong type. The expected
//! contract, one bad value costs only that field and `DD_API_KEY` survives,
//! is a design decision for the config owner (today the whole environment
//! source is dropped). The INIT-panic cases are not a policy question.
//!

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use harness::prelude::*;

const INVOKE_DEADLINE: Duration = secs(10);
const SKETCHES_PATH: &str = "/api/beta/sketches";
const TRACES_PATH: &str = "/api/v0.2/traces";

/// Run one invocation with `extra` in the env and report whether its
/// invocation metric reached the intake with `DD_API_KEY` by the invoke
/// deadline, then shut down cleanly.
async fn runs_and_flushes_with_api_key(extra: &[(&str, &str)]) -> bool {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().envs(extra.iter().copied()).spawn();
    let deadline = s
        .invoke("req-1", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the {INVOKE_DEADLINE:?} invoke deadline. {}",
        bc.log_tail(40)
    );
    let with_key = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(SKETCHES_PATH)
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.metric_names()
                        .unwrap()
                        .iter()
                        .any(|n| n == INVOCATIONS_METRIC)
            },
            deadline,
        )
        .await;
    s.shutdown_cleanly(&mut bc).await;
    if !with_key {
        eprintln!(
            "no {INVOCATIONS_METRIC} reached the intake with DD_API_KEY. Intake:\n{}\n{}",
            s.intake.summary(),
            bc.log_tail(40)
        );
    }
    with_key
}

/// One wrong field at a time, for the fields the review names. Each must
/// cost only itself. One test per case so none runs into the slow-test
/// timeout. Fields with a lenient deserializer, and every extension field,
/// already cost only themselves: those tests run in CI and keep it so.
macro_rules! one_wrong_field_costs_only_itself {
    ($name:ident, $key:literal, $value:literal) => {
        #[tokio::test(flavor = "multi_thread")]
        #[serial_test::serial(bottlecap_ports)]
        async fn $name() {
            assert!(
                runs_and_flushes_with_api_key(&[($key, $value)]).await,
                "{}={} cost more than itself",
                $key,
                $value
            );
        }
    };
}

one_wrong_field_costs_only_itself!(
    wrong_type_flush_strategy,
    "DD_SERVERLESS_FLUSH_STRATEGY",
    "1000"
);
one_wrong_field_costs_only_itself!(wrong_type_flush_timeout, "DD_FLUSH_TIMEOUT", "soon");
one_wrong_field_costs_only_itself!(
    wrong_type_processing_rules,
    "DD_LOGS_CONFIG_PROCESSING_RULES",
    "1"
);
one_wrong_field_costs_only_itself!(wrong_type_log_level, "DD_LOG_LEVEL", "[a]");

/// A proxy that records the first line of every connection (a `CONNECT host:443`)
/// and refuses it. As `DD_PROXY_HTTPS`, it makes a request to a real Datadog site
/// visible, where the default closed-port proxy would make it fail unrecorded.
async fn recording_proxy() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let recorder = std::sync::Arc::clone(&recorder);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                recorder.lock().unwrap().push(line);
                let _ = sock
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    .await;
            });
        }
    });
    (url, seen)
}

/// Run one invocation with `site` and no intake URL overrides, so every pipeline
/// derives its URL from the site, then shut down cleanly. Returns the scenario and
/// the connections the recording proxy saw.
async fn run_on_site_without_overrides(site: &str) -> (Scenario, Vec<String>) {
    let s = Scenario::start(FaultMode::Ok).await;
    let (proxy_url, proxy_seen) = recording_proxy().await;
    let mut bc = s
        .bottlecap()
        .remove_env("DD_DD_URL")
        .remove_env("DD_URL")
        .remove_env("DD_APM_DD_URL")
        .remove_env("DD_LOGS_CONFIG_LOGS_DD_URL")
        .env("DD_PROXY_HTTPS", &proxy_url)
        .env("DD_SITE", site)
        .spawn();
    let deadline = s
        .invoke("req-1", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the {INVOKE_DEADLINE:?} invoke deadline. {}",
        bc.log_tail(40)
    );
    // SHUTDOWN flushes, so every request is made by the time the process exits.
    s.shutdown_cleanly(&mut bc).await;
    let seen = proxy_seen.lock().unwrap().clone();
    (s, seen)
}

/// Control for the test below: with a valid site and no overrides, the flush goes
/// to that site through the proxy, so the proxy does see a send to a real site.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn valid_site_without_overrides_is_seen_by_the_proxy() {
    let (_s, seen) = run_on_site_without_overrides("datadoghq.com").await;
    assert!(
        seen.iter().any(|line| line.contains("datadoghq.com")),
        "the recording proxy saw no request to the site: {seen:?}"
    );
}

/// An invalid `DD_SITE` with no URL override: like datadog-agent, nothing that
/// derives its URL from the site is sent, and nothing falls back to another
/// region. The extension still registers, reaches `/next` and exits cleanly.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn invalid_site_does_not_crash_init() {
    let (s, seen) = run_on_site_without_overrides("datadoghq.com/bad path").await;
    // Counting is the point here: no request of any kind may leave the extension.
    assert!(
        seen.is_empty(),
        "data was sent through the proxy with an invalid site: {seen:?}"
    );
    assert!(
        s.intake.requests().is_empty(),
        "data was sent with an invalid site. Intake:\n{}",
        s.intake.summary()
    );
    let api_intake_requests: Vec<String> = s
        .api
        .request_lines()
        .into_iter()
        .filter(|line| !line.contains("/extension/") && !line.contains("/telemetry"))
        .collect();
    assert!(
        api_intake_requests.is_empty(),
        "data was sent to the extensions API address: {api_intake_requests:?}"
    );
}

/// A flush strategy with interval 0 falls back to the default strategy. It
/// must not reach `tokio::time::interval(0)`, which panics.
macro_rules! zero_flush_interval_runs_and_flushes {
    ($name:ident, $strategy:literal) => {
        #[tokio::test(flavor = "multi_thread")]
        #[serial_test::serial(bottlecap_ports)]
        async fn $name() {
            assert!(
                runs_and_flushes_with_api_key(&[("DD_SERVERLESS_FLUSH_STRATEGY", $strategy)]).await
            );
        }
    };
}

zero_flush_interval_runs_and_flushes!(periodically_zero_runs_and_flushes, "periodically,0");
zero_flush_interval_runs_and_flushes!(end_zero_runs_and_flushes, "end,0");
zero_flush_interval_runs_and_flushes!(continuously_zero_runs_and_flushes, "continuously,0");

/// Managed Instance mode keeps a configured continuous strategy, so
/// `continuously,0` reaches the flush interval there too.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn continuously_zero_runs_and_flushes_managed_instance() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s
        .bottlecap()
        .managed_instance()
        .flush_strategy("continuously,0")
        .spawn();
    let startup = bc.startup_deadline();
    assert!(
        s.wait_next_or_exit(&mut bc, 1, startup).await,
        "no /next poll. {}",
        bc.log_tail(40)
    );
    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    // The fallback continuous interval is longer than the test, so the
    // metric goes out with the flush at SHUTDOWN.
    s.shutdown_cleanly(&mut bc).await;
    let with_key = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(SKETCHES_PATH)
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.metric_names()
                        .unwrap()
                        .iter()
                        .any(|n| n == INVOCATIONS_METRIC)
            },
            Instant::now(),
        )
        .await;
    assert!(
        with_key,
        "no {INVOCATIONS_METRIC} reached the intake. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
}

/// Run one invocation with `extra` in the env, post a trace to the trace agent, and check
/// that the trace reaches the trace intake with `DD_API_KEY`, then shut down cleanly.
async fn trace_reaches_intake_with(extra: &[(&str, &str)]) {
    const TRACE_ID: u64 = 7;
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().envs(extra.iter().copied()).spawn();
    let deadline = s
        .invoke("req-1", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    let status = post_trace(msgpack_trace(TRACE_ID, 0), STARTUP_BUDGET).await;
    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let sent = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(TRACES_PATH)
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.trace_ids().is_ok_and(|ids| ids.contains(&TRACE_ID))
            },
            deadline,
        )
        .await;
    s.shutdown_cleanly(&mut bc).await;
    assert_eq!(
        status,
        Ok(200),
        "the trace agent did not accept the trace. {}",
        bc.log_tail(40)
    );
    assert!(
        released,
        "no /next after the invocation. {}",
        bc.log_tail(40)
    );
    assert!(
        sent,
        "the trace never reached the intake with DD_API_KEY. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
}

/// A proxy URL that does not parse is dropped with one error. The intake URLs here are
/// plain HTTP, which an HTTPS proxy does not carry, so delivery still works.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn malformed_proxy_https_keeps_serving() {
    trace_reaches_intake_with(&[("DD_PROXY_HTTPS", "http://bad proxy")]).await;
}

/// A TLS cert file that cannot be read is dropped with one error.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn unreadable_tls_cert_file_keeps_serving() {
    trace_reaches_intake_with(&[("DD_TLS_CERT_FILE", "/nonexistent/datadog-ca.pem")]).await;
}
