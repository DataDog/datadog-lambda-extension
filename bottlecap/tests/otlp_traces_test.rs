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

//! OTLP traces: the real `bottlecap` binary drops a span with a malformed trace ID and
//! still sends the valid spans of the same export.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use harness::prelude::*;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;

const OTLP_HTTP_PORT: u16 = 4318;
const TRACES_PATH: &str = "/api/v0.2/traces";
const VALID_TRACE_ID_LOW: u64 = 0x1122_3344_5566_7788;

fn span(trace_id: Vec<u8>, span_id: u64, name: &str) -> Span {
    Span {
        trace_id,
        span_id: span_id.to_be_bytes().to_vec(),
        name: name.to_string(),
        kind: 2,
        start_time_unix_nano: 1_700_000_000_000_000_000,
        end_time_unix_nano: 1_700_000_000_100_000_000,
        ..Default::default()
    }
}

/// One export with a span whose trace ID is 4 bytes and a span with a valid 16-byte ID.
fn export() -> Vec<u8> {
    let mut valid_trace_id = 0xaabb_ccdd_eeff_0011_u64.to_be_bytes().to_vec();
    valid_trace_id.extend(VALID_TRACE_ID_LOW.to_be_bytes());
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".to_string(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(
                            "otlp-traces-test".to_string(),
                        )),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "test".to_string(),
                    ..Default::default()
                }),
                spans: vec![
                    span(vec![1, 2, 3, 4], 1, "short-trace-id"),
                    span(valid_trace_id, 2, "valid"),
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

/// POST a protobuf export to the extension's OTLP listener, retrying until it accepts the
/// connection. Returns the HTTP status.
async fn post_traces(body: Vec<u8>, budget: Duration) -> Result<u16, String> {
    // Test-only client towards the local OTLP listener; the FIPS adapter is for production.
    #[allow(clippy::disallowed_methods)]
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client");
    let start = std::time::Instant::now();
    let mut last: String;
    loop {
        let result = client
            .post(format!("http://127.0.0.1:{OTLP_HTTP_PORT}/v1/traces"))
            .header("content-type", "application/x-protobuf")
            .body(body.clone())
            .send()
            .await;
        match result {
            Ok(r) => return Ok(r.status().as_u16()),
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

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn span_with_short_trace_id_is_dropped_and_valid_span_is_sent() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s
        .bottlecap()
        .env(
            "DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT",
            &format!("127.0.0.1:{OTLP_HTTP_PORT}"),
        )
        .spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    let status = post_traces(export(), STARTUP_BUDGET).await;

    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let sent = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(TRACES_PATH)
                    && r.trace_ids()
                        .is_ok_and(|ids| ids.contains(&VALID_TRACE_ID_LOW))
            },
            deadline,
        )
        .await;

    s.shutdown_cleanly(&mut bc).await;
    assert_eq!(
        status,
        Ok(200),
        "the OTLP listener did not accept the export. {}",
        bc.log_tail(40)
    );
    assert!(
        released,
        "no /next after the invocation. {}",
        bc.log_tail(40)
    );
    assert!(
        sent,
        "the valid span never reached the trace intake by its invoke deadline. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    let spans: Vec<_> = s
        .intake
        .requests_to(TRACES_PATH)
        .iter()
        .flat_map(|r| r.spans().unwrap())
        .collect();
    assert!(
        spans.iter().all(|span| span.trace_id == VALID_TRACE_ID_LOW),
        "a span other than the valid one was sent: {spans:?}"
    );
}
