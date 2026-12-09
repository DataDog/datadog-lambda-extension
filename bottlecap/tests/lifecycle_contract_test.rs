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

//! Lifecycle contract tests: the real `bottlecap` binary against a fake
//! Extensions API. Each test asserts what Lambda, the tracer or the customer
//! would observe (calls to `/next`, process exit, time to exit, responses to
//! the tracer, data at the intake), never internal state.
//!
//! Every test here spawns the binary, which binds fixed ports, so each one
//! carries `#[serial_test::serial(bottlecap_ports)]` (for `cargo test`) and
//! the binary is in the `fixed-ports` nextest group.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use fixtures::invocation::BASE_NS;
use harness::prelude::*;

const INVOKE_DEADLINE: Duration = secs(10);

/// Happy path, also a self-test of the harness: an invocation ends, the
/// extension flushes to the intake and calls `/next` again, then exits on
/// SHUTDOWN with no panic.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn invoke_then_shutdown_exits_cleanly() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();

    let deadline = s
        .invoke("req-1", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();
    s.api
        .send_telemetry(&[function_log("hello from the function")], STARTUP_BUDGET)
        .await
        .unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the {INVOKE_DEADLINE:?} invoke deadline. {}",
        bc.log_tail(40)
    );

    // Read the intake before SHUTDOWN: its final flush would hide a missing
    // end-of-invocation flush.
    // Enhanced metrics are distributions, so they land on the sketches path.
    let metrics = [
        s.intake.requests_to("/api/beta/sketches"),
        s.intake.requests_to("/api/v2/series"),
    ]
    .concat();
    let metrics_keyed = metrics.iter().all(|r| r.api_key() == Some(TEST_API_KEY));
    let invocations_flushed = metrics.iter().any(|r| {
        r.metric_names()
            .unwrap()
            .iter()
            .any(|n| n == INVOCATIONS_METRIC)
    });
    let log_flushed = s.intake.requests_to("/api/v2/logs").iter().any(|r| {
        r.api_key() == Some(TEST_API_KEY)
            && r.body_text().unwrap().contains("hello from the function")
    });
    s.shutdown_cleanly(&mut bc).await;

    // The end-of-invocation flush reached the intake, each payload with the
    // configured key.
    assert!(
        invocations_flushed,
        "no {INVOCATIONS_METRIC} flushed before SHUTDOWN. Intake:\n{}",
        s.intake.summary()
    );
    assert!(
        metrics_keyed,
        "a metrics payload without the API key. Intake:\n{}",
        s.intake.summary()
    );
    assert!(
        log_flushed,
        "the function log was not flushed with the API key before SHUTDOWN. Intake:\n{}",
        s.intake.summary()
    );
}

/// Lambda starts the runtime, and the tracer's first `/info` call, once every
/// extension has registered, not at the extension's first `/next`. The fake
/// probes the trace agent port while it handles register, so the trace agent
/// must already be listening by then.
async fn assert_trace_agent_listens_before_register(managed_instance: bool) {
    let s = Scenario::start(FaultMode::Ok).await;
    let builder = s.bottlecap();
    let mut bc = if managed_instance {
        builder.managed_instance().spawn()
    } else {
        builder.spawn()
    };

    assert!(
        s.api.wait_for_next_calls(1, bc.startup_deadline()).await,
        "no /next poll. {}",
        bc.log_tail(40)
    );
    assert_eq!(
        s.api.trace_agent_listening_at_register(),
        Some(true),
        "the trace agent was not listening on 8126 when the extension registered. {}",
        bc.log_tail(40)
    );
    // Only the startup order matters here. The process is killed rather than
    // shut down because the On-Demand loop does not yet act on a SHUTDOWN that
    // answers the first `/next`.
    bc.assert_no_panic();
    bc.kill();
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn trace_agent_listens_before_register() {
    assert_trace_agent_listens_before_register(false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn trace_agent_listens_before_register_managed_instance() {
    assert_trace_agent_listens_before_register(true).await;
}

/// POSTs `body` to `/lambda/<path>` on the lifecycle listener, as a tracer does for
/// `request_id`, and returns the response. Panics after `deadline`.
async fn tracer_call(
    path: &str,
    request_id: &str,
    headers: &[(&str, &str)],
    body: &serde_json::Value,
    deadline: Instant,
) -> reqwest::Response {
    // Test-only client towards the local lifecycle listener.
    #[allow(clippy::disallowed_methods)]
    let client = reqwest::Client::builder().build().unwrap();
    let mut request = client
        .post(format!("http://127.0.0.1:{LIFECYCLE_PORT}/lambda/{path}"))
        .header("lambda-runtime-aws-request-id", request_id)
        .json(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    tokio::time::timeout_at(deadline.into(), request.send())
        .await
        .unwrap_or_else(|_| panic!("{path} exceeded the invocation deadline"))
        .unwrap()
}

/// The .NET tracer consumes the trace headers returned by start-invocation.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn express_event_without_redrive_count_returns_trace_context() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();
    let deadline = s
        .invoke("req-express", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-express", true).await.unwrap();

    let context: serde_json::Value =
        serde_json::from_str(&fixtures::events::payload("step_function_express_event")).unwrap();
    let response = tracer_call(
        "start-invocation",
        "req-express",
        &[("x-datadog-tracing-enabled", "false")],
        &serde_json::json!({"_datadog": context}),
        deadline,
    )
    .await;

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers().get("x-datadog-trace-id"),
        Some(&reqwest::header::HeaderValue::from_static(
            "4284077050596024822"
        )),
        "Express trace context was not returned to the tracer. {}",
        bc.log_tail(40)
    );
    assert_eq!(
        response.headers().get("x-datadog-tags"),
        Some(&reqwest::header::HeaderValue::from_static(
            "_dd.p.tid=f1a18940a433d46"
        )),
        "Express trace ID high bits were not returned to the tracer. {}",
        bc.log_tail(40)
    );

    deliver_runtime_done(&s.api, "req-express", true)
        .await
        .unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the invocation deadline. {}",
        bc.log_tail(40)
    );
    s.shutdown_cleanly(&mut bc).await;
}

/// With a periodic flush strategy the extension handles telemetry while it waits for `/next`,
/// so `platform.start` can reach it before the INVOKE. The `aws.lambda` span must still start
/// at `platform.start`, and the API Gateway span must still end with it.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn platform_start_before_invoke_keeps_span_times() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().flush_strategy("periodically,60000").spawn();

    // The extension handles the first INVOKE before it reads any telemetry, so the race needs a
    // second invocation.
    let deadline = s
        .invoke("req-1", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the invocation deadline. {}",
        bc.log_tail(40)
    );

    // Lambda sends req-1's `platform.report` only after the second `/next`, and before req-2's
    // `platform.start`.
    s.api
        .send_telemetry(&[platform_report("req-1")], STARTUP_BUDGET)
        .await
        .unwrap();

    // Deliver req-2's `platform.start` while `/next` is open. It is a warm start, so there is no
    // `platform.initStart`. Answer `/next` only after the extension has logged the event, which it
    // does before it passes the event on. The logger writes JSON, so the quotes are escaped.
    let start_deadline = Instant::now() + INVOKE_DEADLINE;
    deliver_start(&s.api, "req-2", false).await.unwrap();
    assert!(
        bc.wait_for_log(r#"PlatformStart { request_id: \"req-2\""#, start_deadline)
            .await,
        "the extension did not handle req-2's platform.start. {}",
        bc.log_tail(40)
    );
    let deadline = s.api.push_invoke("req-2", INVOKE_DEADLINE);

    // The tracer's calls. API Gateway received the request at the fixtures' base time.
    let mut event: serde_json::Value =
        serde_json::from_str(&fixtures::events::payload("api_gateway_rest_event")).unwrap();
    event["requestContext"]["requestTimeEpoch"] = (BASE_NS / 1_000_000).into();
    let response = tracer_call("start-invocation", "req-2", &[], &event, deadline).await;
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "start-invocation"
    );
    // The tracer's root span is span 2 of trace 1.
    let response = tracer_call(
        "end-invocation",
        "req-2",
        &[
            ("x-datadog-trace-id", "1"),
            ("x-datadog-span-id", "2"),
            ("x-datadog-sampling-priority", "1"),
        ],
        &serde_json::json!({"statusCode": 200}),
        deadline,
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::OK, "end-invocation");
    // The extension answers each call before it handles it, so wait until it logs both as
    // handled. In Lambda, `platform.runtimeDone` comes after the handler returns.
    for line in [
        "Processing UniversalInstrumentationStart for request_id: req-2",
        "Buffered UniversalInstrumentationEnd for request_id: req-2",
    ] {
        assert!(
            bc.wait_for_log(line, deadline).await,
            "no {line:?} log. {}",
            bc.log_tail(40)
        );
    }
    deliver_runtime_done(&s.api, "req-2", true).await.unwrap();
    assert!(
        s.api.wait_for_next_calls(3, deadline).await,
        "no third /next within the invocation deadline. {}",
        bc.log_tail(40)
    );
    s.shutdown_cleanly(&mut bc).await;

    // Trace 1's spans, in ms after API Gateway received the request. `aws.lambda` starts at
    // `platform.start` (50 ms) and runs for the `runtimeDone` duration (98.5 ms). The API
    // Gateway span ends with it.
    let ms_after_request = |ns: i64| (ns - BASE_NS) as f64 / 1e6;
    let mut spans: Vec<String> = s
        .intake
        .requests_to("/api/v0.2/traces")
        .iter()
        .filter(|r| r.api_key() == Some(TEST_API_KEY))
        .flat_map(|r| r.spans().unwrap())
        .filter(|span| span.trace_id == 1)
        .map(|span| {
            format!(
                "{} {}..{} ms",
                span.name,
                ms_after_request(span.start),
                ms_after_request(span.start + span.duration)
            )
        })
        .collect();
    spans.sort();
    assert_eq!(
        spans,
        ["aws.apigateway 0..148.5 ms", "aws.lambda 50..148.5 ms"],
        "Intake:\n{}",
        s.intake.summary()
    );
}
