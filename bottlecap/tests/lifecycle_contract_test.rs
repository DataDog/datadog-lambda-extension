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

/// A Step Functions "Lambda Root" payload carries `x-datadog-tags` as is. A `_dd.p.tid` that is
/// not 1 to 16 hex chars must not reach the response headers or crash the listener.
async fn assert_malformed_tid_is_dropped(tid: &str) {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();
    let deadline = s
        .invoke("req-tid", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-tid", true).await.unwrap();

    let context = serde_json::json!({
        "Execution": {
            "Id": "arn:aws:states:us-east-1:123456789012:execution:ExampleStateMachine:aa6c9316-713a-41d4-9c30-61131716744f"
        },
        "State": {
            "Name": "InvokeLambda",
            "EnteredTime": "2024-07-30T20:46:20.824Z",
            "RetryCount": 0
        },
        "StateMachine": {
            "Id": "arn:aws:states:us-east-1:123456789012:stateMachine:ExampleStateMachine"
        },
        "x-datadog-trace-id": "5821803790426892636",
        "x-datadog-tags": format!("_dd.p.dm=-0,_dd.p.tid={tid}"),
        "serverless-version": "v1"
    });
    let response = tracer_call(
        "start-invocation",
        "req-tid",
        &[("x-datadog-tracing-enabled", "false")],
        &serde_json::json!({"_datadog": context}),
        deadline,
    )
    .await;

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers().get("x-datadog-trace-id"),
        Some(&reqwest::header::HeaderValue::from_static(
            "5821803790426892636"
        )),
        "the trace context was not returned to the tracer. {}",
        bc.log_tail(40)
    );
    assert_eq!(
        response.headers().get("x-datadog-tags"),
        None,
        "the malformed _dd.p.tid was returned to the tracer"
    );

    deliver_runtime_done(&s.api, "req-tid", true).await.unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the invocation deadline. {}",
        bc.log_tail(40)
    );
    s.shutdown_cleanly(&mut bc).await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn tid_with_newline_is_dropped_from_trace_context() {
    assert_malformed_tid_is_dropped("672a7cb1\n0000000").await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn tid_that_is_not_hex_is_dropped_from_trace_context() {
    assert_malformed_tid_is_dropped("672a7cb1zz000000").await;
}

/// Invocations before the RSS baseline. In Linux runs of this test, RSS levels off by invocation 500.
const MEMORY_WARMUP: usize = 500;
/// Invocations measured after the baseline.
const MEMORY_MEASURED: usize = 3000;
/// Allowed RSS growth over the measured invocations. A leak of 2 KiB per invocation grows
/// about 6 MiB in 3,000 invocations. Without a leak, RSS moves about 1 MiB.
const MEMORY_GROWTH_LIMIT_KB: u64 = 3 * 1024;

/// Runs warm invocations, calling `per_invocation` with each request ID and deadline between
/// `platform.start` and `platform.runtimeDone`, and sending each invocation's `platform.report`
/// after the next `/next`, as Lambda does. On Linux, asserts that RSS grows by at most
/// [`MEMORY_GROWTH_LIMIT_KB`] after the warm-up. Then shuts down cleanly.
async fn assert_memory_stays_bounded(
    s: &Scenario,
    mut bc: BottlecapProcess,
    per_invocation: impl AsyncFn(&str, Instant),
) {
    // Without a memory measurement, a few invocations still check the calls and the shutdown.
    let (warmup, measured) = if BottlecapProcess::can_measure_memory() {
        (MEMORY_WARMUP, MEMORY_MEASURED)
    } else {
        (0, 10)
    };
    let mut poll_by = bc.startup_deadline();
    let mut rss_baseline = None;
    for n in 1..=warmup + measured {
        let request_id = format!("req-{n}");
        let deadline = s
            .invoke(&request_id, INVOKE_DEADLINE, n, poll_by)
            .await
            .unwrap_or_else(|| panic!("no /next poll {n}. {}", bc.log_tail(40)));
        // Lambda sends the previous invocation's report after the next `/next`. The extension
        // releases that invocation's state on it.
        if n > 1 {
            s.api
                .send_telemetry(
                    &[platform_report(&format!("req-{}", n - 1))],
                    STARTUP_BUDGET,
                )
                .await
                .unwrap();
        }
        deliver_start(&s.api, &request_id, n == 1).await.unwrap();
        per_invocation(&request_id, deadline).await;
        deliver_runtime_done(&s.api, &request_id, true)
            .await
            .unwrap();
        poll_by = deadline;
        if n == warmup {
            rss_baseline = bc.rss_kb();
        }
    }
    assert!(
        s.api
            .wait_for_next_calls(warmup + measured + 1, poll_by)
            .await,
        "no /next after the last invocation. {}",
        bc.log_tail(40)
    );

    if BottlecapProcess::can_measure_memory() {
        let baseline = rss_baseline.expect("no RSS after the warm-up");
        let end = bc.rss_kb().expect("no RSS after the last invocation");
        let growth = end.saturating_sub(baseline);
        assert!(
            growth <= MEMORY_GROWTH_LIMIT_KB,
            "RSS grew {growth} KiB over {measured} invocations ({baseline} -> {end} KiB). {}",
            bc.log_tail(40)
        );
    }
    s.shutdown_cleanly(&mut bc).await;
}

/// With universal instrumentation, the tracer calls start-invocation and end-invocation on
/// every invocation. Over many warm invocations, the extension's memory must stay bounded.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn universal_instrumentation_memory_stays_bounded() {
    let s = Scenario::start(FaultMode::Ok).await;
    let bc = s.bottlecap().spawn();
    // Test-only client towards the local lifecycle listener.
    #[allow(clippy::disallowed_methods)]
    let client = reqwest::Client::builder().build().unwrap();
    let event: serde_json::Value =
        serde_json::from_str(&fixtures::events::payload("api_gateway_http_event")).unwrap();

    assert_memory_stays_bounded(&s, bc, async |request_id, deadline| {
        for (path, body) in [
            ("start-invocation", event.clone()),
            ("end-invocation", serde_json::json!({"statusCode": 200})),
        ] {
            let response = tokio::time::timeout_at(
                deadline.into(),
                client
                    .post(format!("http://127.0.0.1:{LIFECYCLE_PORT}/lambda/{path}"))
                    .header("lambda-runtime-aws-request-id", request_id)
                    .json(&body)
                    .send(),
            )
            .await
            .unwrap_or_else(|_| panic!("{path} for {request_id} exceeded the invocation deadline"))
            .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
        }
    })
    .await;
}

/// Runtime API cycles (next event, then response) through the proxy per invocation. The proxy
/// keeps less memory per leaked task than the lifecycle listener, so one cycle per invocation
/// stays under [`MEMORY_GROWTH_LIMIT_KB`] even with a leak. The proxy does not link its calls to
/// the extension's invocations.
const PROXY_CYCLES_PER_INVOCATION: usize = 5;

/// The proxy in front of the Lambda Runtime API handles the runtime's calls for the next event
/// and for the response on every invocation. Over many warm invocations, the extension's memory
/// must stay bounded. The Datadog wrapper with Data Streams Monitoring starts the proxy.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn runtime_api_proxy_memory_stays_bounded() {
    let s = Scenario::start(FaultMode::Ok).await;
    let bc = s
        .bottlecap()
        .env("AWS_LAMBDA_EXEC_WRAPPER", "/opt/datadog_wrapper")
        .env("DD_DATA_STREAMS_ENABLED", "true")
        .spawn();
    // Test-only client towards the local Runtime API proxy.
    #[allow(clippy::disallowed_methods)]
    let client = reqwest::Client::builder().build().unwrap();
    let base = format!("http://127.0.0.1:{PROXY_PORT}/2018-06-01/runtime/invocation");
    let event = fixtures::events::sqs_event(1, 256).to_string();

    assert_memory_stays_bounded(&s, bc, async |request_id, deadline| {
        // The invocation's own ID, so the extension releases its state at its platform.report.
        s.api.set_runtime_next(request_id, event.clone());
        for _ in 0..PROXY_CYCLES_PER_INVOCATION {
            let next = client.get(format!("{base}/next")).send();
            let response = tokio::time::timeout_at(deadline.into(), next)
                .await
                .unwrap_or_else(|_| {
                    panic!("next for {request_id} exceeded the invocation deadline")
                })
                .unwrap();
            assert!(
                response.status().is_success(),
                "next got {}",
                response.status()
            );
            assert_eq!(
                response.headers()["lambda-runtime-aws-request-id"],
                request_id,
                "next has the wrong request ID"
            );
            // The proxy handles the event once its whole body has passed through.
            tokio::time::timeout_at(deadline.into(), response.bytes())
                .await
                .unwrap_or_else(|_| {
                    panic!("next body for {request_id} exceeded the invocation deadline")
                })
                .unwrap();

            let result = client
                .post(format!("{base}/{request_id}/response"))
                .json(&serde_json::json!({"statusCode": 200}))
                .send();
            let response = tokio::time::timeout_at(deadline.into(), result)
                .await
                .unwrap_or_else(|_| {
                    panic!("response for {request_id} exceeded the invocation deadline")
                })
                .unwrap();
            assert!(
                response.status().is_success(),
                "response got {}",
                response.status()
            );
        }

        if request_id == "req-1" {
            let lines = s.api.request_lines();
            for line in [
                "GET /2018-06-01/runtime/invocation/next".to_string(),
                format!("POST /2018-06-01/runtime/invocation/{request_id}/response"),
            ] {
                assert!(
                    lines.contains(&line),
                    "the proxy did not forward {line}: {lines:?}"
                );
            }
        }
    })
    .await;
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
