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

//! OTLP metrics forwarding contract: with `DD_METRICS_OTEL_ENABLED`, as a tracer sets it, the
//! real `bottlecap` binary accepts an OTLP export on the tracers' default port and forwards it
//! unchanged to the OTLP intake, with the API key and the metric config header.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use harness::prelude::*;

const OTLP_HTTP_PORT: u16 = 4318;
const METRICS_PATH: &str = "/v1/metrics";
const METRICS_EXPORT: &str = r#"{"resourceMetrics":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"otlp-forwarding-test"}},{"key":"runtime-id","value":{"stringValue":"8f0c1c9e-runtime"}}]},"scopeMetrics":[{"scope":{"name":"test"},"metrics":[{"name":"otlp.forwarding.requests","sum":{"aggregationTemporality":1,"isMonotonic":true,"dataPoints":[{"asInt":"3","timeUnixNano":"1700000000000000000"}]}}]}]}]}"#;

/// POST a JSON export to the extension's OTLP listener, retrying until it accepts the
/// connection.
async fn post_metrics(
    body: Vec<u8>,
    content_encoding: Option<&str>,
    budget: Duration,
) -> Result<reqwest::Response, String> {
    // Test-only client towards the local OTLP listener; the FIPS adapter is for production.
    #[allow(clippy::disallowed_methods)]
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client");
    let start = std::time::Instant::now();
    let mut last: String;
    loop {
        let mut request = client
            .post(format!("http://127.0.0.1:{OTLP_HTTP_PORT}{METRICS_PATH}"))
            .header("content-type", "application/json");
        if let Some(encoding) = content_encoding {
            request = request.header("content-encoding", encoding);
        }
        match request.body(body.clone()).send().await {
            Ok(r) => return Ok(r),
            Err(e) => last = e.to_string(),
        }
        if start.elapsed() > budget {
            return Err(format!(
                "OTLP listener not reachable within {budget:?}: {last}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Size of each export in the queue cap test: under the listener's 2 MiB body limit, and ten of
/// them fit the 20 MiB proxy queue while eleven do not.
const LARGE_EXPORT_BYTES: usize = 2_000_000;

/// An uncompressed export of `LARGE_EXPORT_BYTES` that starts with `{"export":<n>}`.
fn large_export(n: usize) -> Vec<u8> {
    let mut body = format!(r#"{{"export":{n}}}"#).into_bytes();
    body.resize(LARGE_EXPORT_BYTES, b' ');
    body
}

fn is_export(request: &IntakeRequest, n: usize) -> bool {
    request.path == METRICS_PATH
        && request.api_key() == Some(TEST_API_KEY)
        && request
            .body_text()
            .is_ok_and(|text| text.starts_with(&format!(r#"{{"export":{n}}}"#)))
}

/// SVLS-10128: once the proxy queue holds its byte cap, an export gets 429 with Retry-After and
/// is not queued. Everything accepted before it still reaches the intake, and after the flush
/// the queue has room again.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn full_proxy_queue_returns_429_and_accepts_again_after_flush() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().env("DD_METRICS_OTEL_ENABLED", "true").spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    // With the `end` flush strategy nothing flushes mid-invocation, so the queue only grows.
    let mut statuses = Vec::new();
    for n in 0..10 {
        let response = post_metrics(large_export(n), None, STARTUP_BUDGET)
            .await
            .unwrap();
        statuses.push(response.status().as_u16());
    }
    let rejected = post_metrics(large_export(10), None, STARTUP_BUDGET)
        .await
        .unwrap();
    let rejected_status = rejected.status().as_u16();
    let retry_after = rejected
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let flushed = s
        .intake
        .wait_for(10, |r| (0..10).any(|n| is_export(r, n)), deadline)
        .await;

    assert_eq!(
        statuses,
        vec![200; 10],
        "an export under the cap was rejected"
    );
    assert_eq!(rejected_status, 429, "{}", bc.log_tail(40));
    assert_eq!(retry_after.as_deref(), Some("1"));
    assert!(
        released,
        "no /next after the invocation. {}",
        bc.log_tail(40)
    );
    assert!(
        flushed,
        "the accepted exports never reached the OTLP intake by the invoke deadline. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    assert!(
        !s.intake.requests().iter().any(|r| is_export(r, 10)),
        "the rejected export was queued anyway"
    );

    // The tracer retries the rejected export on the next invocation; the flush freed the room.
    let deadline = s
        .invoke("req-2", secs(10), 2, deadline)
        .await
        .unwrap_or_else(|| panic!("no second /next poll. {}", bc.log_tail(40)));
    let retried = post_metrics(large_export(10), None, STARTUP_BUDGET)
        .await
        .unwrap()
        .status()
        .as_u16();
    deliver_start(&s.api, "req-2", false).await.unwrap();
    deliver_runtime_done(&s.api, "req-2", true).await.unwrap();
    let released = s.api.wait_for_next_calls(3, deadline).await;
    let forwarded = s.intake.wait_for(1, |r| is_export(r, 10), deadline).await;

    s.shutdown_cleanly(&mut bc).await;
    assert_eq!(retried, 200, "the queue had no room after the flush");
    assert!(
        released,
        "no /next after the second invocation. {}",
        bc.log_tail(40)
    );
    assert!(
        forwarded,
        "the retried export never reached the OTLP intake. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn metrics_export_is_forwarded_unchanged_with_metric_config_header() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().env("DD_METRICS_OTEL_ENABLED", "true").spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(METRICS_EXPORT.as_bytes()).unwrap();
    let body = gzip.finish().unwrap();
    let status = post_metrics(body.clone(), Some("gzip"), STARTUP_BUDGET)
        .await
        .unwrap()
        .status()
        .as_u16();

    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let forwarded = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path == METRICS_PATH
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.body_text().is_ok_and(|text| text == METRICS_EXPORT)
            },
            deadline,
        )
        .await;

    s.shutdown_cleanly(&mut bc).await;
    assert_eq!(status, 200, "the OTLP listener rejected the export");
    assert!(
        released,
        "no /next after the invocation. {}",
        bc.log_tail(40)
    );
    assert!(
        forwarded,
        "the export never reached the OTLP intake with the API key by its invoke deadline. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    let sent = s.intake.requests_to(METRICS_PATH);
    let request = sent.first().unwrap();
    assert_eq!(
        request.header("dd-otel-metric-config"),
        Some(
            r#"{"resource_attributes_as_tags": false, "instrumentation_scope_metadata_as_tags": true}"#
        )
    );
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("content-encoding"), Some("gzip"));
    assert_eq!(
        request.body, body,
        "the export was not forwarded byte for byte"
    );
}
