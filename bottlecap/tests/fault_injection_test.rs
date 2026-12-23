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

//! Fault-injection contract tests: the real `bottlecap` binary against a fake
//! Extensions API and an intake that misbehaves. Each test asserts what Lambda
//! or the customer would observe: the Invoke phase ends before the deadline,
//! the faulted request reaches the intake, and nothing panics.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use harness::prelude::*;
use libdd_trace_protobuf::pb;
use prost::Message as _;
use tokio::io::AsyncReadExt;

const TRACES_PATH: &str = "/api/v0.2/traces";
const LOGS_PATH: &str = "/api/v2/logs";

/// The root span with `trace_id` from an accepted trace request.
fn decoded_root_span(request: &IntakeRequest, trace_id: u64) -> pb::Span {
    let body = request.decoded_body().expect("decode intake body");
    let payload = pb::AgentPayload::decode(body.as_slice()).expect("decode AgentPayload");
    payload
        .tracer_payloads
        .into_iter()
        .flat_map(|payload| payload.chunks)
        .flat_map(|chunk| chunk.spans)
        .find(|span| span.trace_id == trace_id)
        .expect("the trace must reach the intake")
}

/// The size of `message` as a JSON string, without its quotes.
fn escaped_size(message: &str) -> usize {
    serde_json::to_string(message).unwrap().len() - 2
}

/// The function log [`end_invocation_and_wait`] sends for `request_id`.
fn log_text(request_id: &str) -> String {
    format!("log for {request_id}")
}

/// Deliver `platform.start`, a log and `runtimeDone` for `request_id`, then
/// return whether `/next` call number `next_call` arrived by `deadline`, the
/// INVOKE's.
async fn end_invocation_and_wait(
    s: &Scenario,
    request_id: &str,
    cold_start: bool,
    next_call: usize,
    deadline: Instant,
) -> bool {
    deliver_start(&s.api, request_id, cold_start).await.unwrap();
    s.api
        .send_telemetry(&[function_log(&log_text(request_id))], STARTUP_BUDGET)
        .await
        .unwrap();
    deliver_runtime_done(&s.api, request_id, true)
        .await
        .unwrap();
    s.api.wait_for_next_calls(next_call, deadline).await
}

/// A peer that accepts the SnapStart credentials connection but never answers the TLS
/// ClientHello must not hold the end-of-invocation flush past Lambda's deadline.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn stalled_aws_credentials_handshake_releases_next() {
    let s = Scenario::start(FaultMode::Ok).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stalled credentials endpoint");
    let credentials_url = format!("https://{}/", listener.local_addr().unwrap());
    let (hello_tx, hello_rx) = tokio::sync::oneshot::channel();
    let _server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept credentials call");
        let mut hello = [0; 5];
        socket
            .read_exact(&mut hello)
            .await
            .expect("read ClientHello");
        hello_tx.send(hello[0]).expect("record ClientHello");
        std::future::pending::<()>().await;
        drop(socket);
    });

    let mut bc = s
        .bottlecap()
        .secret_from(&credentials_url)
        .env("DD_AWS_SECRETS_CONNECT_TIMEOUT", "2")
        .spawn();
    // The 2 s connect timeout leaves wide room for the flush and next poll, and the
    // deadline fails well before a silent peer would close the connection on its own.
    let deadline = s
        .invoke("req-stalled-aws", secs(18), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-stalled-aws", true)
        .await
        .unwrap();
    s.api
        .send_telemetry(&[function_log("stalled AWS credentials")], STARTUP_BUDGET)
        .await
        .unwrap();
    deliver_runtime_done(&s.api, "req-stalled-aws", true)
        .await
        .unwrap();

    let record_type = tokio::time::timeout_at(deadline.into(), hello_rx)
        .await
        .expect("no credentials handshake before invocation deadline")
        .expect("credentials listener closed without a handshake");
    assert_eq!(
        record_type, 22,
        "credentials call did not send a TLS handshake"
    );
    assert!(
        s.api.next_call_at(2).is_none(),
        "the extension called /next while the credentials handshake was stalled"
    );
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "stalled AWS credentials held /next past the invocation deadline. {}",
        bc.log_tail(40)
    );
    s.shutdown_cleanly(&mut bc).await;
}

/// T2 (no hang). A 503 storm must not hold the Invoke phase: retries are
/// bounded and `/next` is called before the deadline.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn status_503_storm_does_not_hold_next() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    s.intake.set_mode(FaultMode::Status(503));
    let released = end_invocation_and_wait(&s, "req-1", true, 2, deadline).await;
    // Read before the fault clears: the end-of-invocation flush sends the log.
    let logs_faulted = s.intake.requests_to(LOGS_PATH).iter().any(|r| {
        r.status == 503
            && r.api_key() == Some(TEST_API_KEY)
            && r.body_text().unwrap().contains(&log_text("req-1"))
    });

    s.intake.set_mode(FaultMode::Ok);
    let exit = s.shutdown(&mut bc).await;
    bc.assert_no_panic();
    assert!(
        released,
        "a 503 storm held /next past the invoke deadline. {}",
        bc.log_tail(40)
    );
    assert!(
        logs_faulted,
        "the storm never hit the logs intake with the function log and the API key. Intake:\n{}",
        s.intake.summary()
    );
    assert!(exit.is_some_and(|e| e.success()), "exit {exit:?}");
}

/// T7 (trace). A trace payload the intake rejects with 413 must be dropped,
/// not redriven forever; the next normal trace still flows and nothing
/// panics. Passes today: the current code drops every non-`Err` result.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn oversized_trace_is_dropped_and_later_traces_flow() {
    let s = Scenario::start(FaultMode::Ok).await;
    s.intake.set_reject_over(Some(1_000_000));
    let mut bc = s.bottlecap().spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    let status = post_trace(msgpack_trace(1, 4_000_000), STARTUP_BUDGET)
        .await
        .unwrap();
    eprintln!("trace agent answered {status} to a 4 MB span");
    let released = end_invocation_and_wait(&s, "req-1", true, 2, deadline).await;
    assert!(
        released,
        "the oversized trace held /next. {}",
        bc.log_tail(40)
    );
    let rejected = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(TRACES_PATH)
                    && r.status == 413
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.trace_ids().unwrap().contains(&1)
            },
            deadline,
        )
        .await;

    s.intake.set_reject_over(None);
    let deadline = s
        .invoke("req-2", secs(10), 2, deadline)
        .await
        .expect("no second /next poll");
    post_trace(msgpack_trace(2, 0), STARTUP_BUDGET)
        .await
        .unwrap();
    let released = end_invocation_and_wait(&s, "req-2", false, 3, deadline).await;
    assert!(released, "no /next after the second invocation");
    let later_trace = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(TRACES_PATH)
                    && r.status == 202
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.trace_ids().unwrap().contains(&2)
            },
            deadline,
        )
        .await;

    s.shutdown_cleanly(&mut bc).await;
    assert!(
        rejected,
        "the 4 MB trace (ID 1) never reached the intake with the API key by its invoke deadline (accepted by the agent: {status}). Intake:\n{}",
        s.intake.summary()
    );
    // The flusher retries the 413 within its flush today; the contract is
    // that the 4 MB trace is never sent again once the rejection is lifted.
    // Matched by size on purpose, not decoded: a negative check must not
    // pass because a body failed to decode.
    let redriven = s
        .intake
        .requests()
        .iter()
        .any(|r| r.path.contains(TRACES_PATH) && r.body_len > 1_000_000 && r.status != 413);
    assert!(
        !redriven,
        "the rejected trace was redriven after the fault cleared. Intake:\n{}",
        s.intake.summary()
    );
    assert!(
        later_trace,
        "trace ID 2, after the rejected one, never arrived with the API key by its invoke deadline. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
}

/// `close_mid_body`: the intake sends a 2xx with headers and part of the body,
/// then closes. The request reached the intake, so this checks only that the
/// extension does not hold `/next` or crash. Passes today.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn intake_closing_mid_body_does_not_hold_next() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    s.intake.set_mode(FaultMode::CloseMidBody);
    let released = end_invocation_and_wait(&s, "req-1", true, 2, deadline).await;
    // Read before the fault clears: the end-of-invocation flush sends the log.
    let logs_faulted = s.intake.requests_to(LOGS_PATH).iter().any(|r| {
        r.mode == "close_mid_body"
            && r.api_key() == Some(TEST_API_KEY)
            && r.body_text().unwrap().contains(&log_text("req-1"))
    });

    s.intake.set_mode(FaultMode::Ok);
    let exit = s.shutdown(&mut bc).await;
    bc.assert_no_panic();
    assert!(
        released,
        "a truncating intake held /next past the invoke deadline. {}",
        bc.log_tail(40)
    );
    assert!(
        logs_faulted,
        "the truncating mode never served the function log with the API key. Intake:\n{}",
        s.intake.summary()
    );
    assert!(exit.is_some_and(|e| e.success()), "exit {exit:?}");
}

/// An errored priority-0 trace is marked for backend retention even when the
/// backend owns stats, without changing its sampling priority.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn backend_owned_stats_rescues_errored_sampled_out_trace() {
    let s = Scenario::start(FaultMode::Ok).await;
    // Backend owns stats: the extension computes none and the tracer sends no
    // `Datadog-Client-Computed-Stats` header (`post_trace` sends none).
    let mut bc = s
        .bottlecap()
        .env("DD_LAMBDA_EXTENSION_COMPUTE_STATS", "false")
        .env("DD_APM_ERROR_TPS", "10")
        .spawn();
    let deadline = s
        .invoke("req-1", secs(10), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));

    let mut traces = fixtures::traces::make_traces(1, 1, false);
    let root = &mut traces[0][0];
    root.error = 1;
    root.metrics
        .insert("_sampling_priority_v1".to_string(), 0.0);
    let trace_id = root.trace_id;
    let status = post_trace(fixtures::traces::v04_msgpack(&traces), STARTUP_BUDGET)
        .await
        .unwrap();
    eprintln!("trace agent answered {status} to the errored priority-0 trace");

    let released = end_invocation_and_wait(&s, "req-1", true, 2, deadline).await;
    let accepted = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(TRACES_PATH)
                    && r.status == 202
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.trace_ids().unwrap().contains(&trace_id)
            },
            deadline,
        )
        .await;

    s.shutdown_cleanly(&mut bc).await;

    assert!(
        released,
        "the errored sampled-out trace held /next. {}",
        bc.log_tail(40)
    );
    assert!(
        accepted,
        "the errored priority-0 trace never reached the intake with the API key (trace agent answered {status}). Intake:\n{}",
        s.intake.summary()
    );
    let request = s
        .intake
        .requests_to(TRACES_PATH)
        .into_iter()
        .find(|r| r.status == 202 && r.api_key() == Some(TEST_API_KEY))
        .expect("accepted trace request");
    let root = decoded_root_span(&request, trace_id);
    assert!(
        root.error != 0,
        "the decoded root span must still be errored. Intake:\n{}",
        s.intake.summary()
    );
    let errors_sr = root.metrics.get("_dd.errors_sr").copied();
    assert!(
        errors_sr.is_some_and(|rate| rate > 0.0),
        "the backend-owned errored trace must be rescued with _dd.errors_sr > 0, got {errors_sr:?}. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    assert_eq!(
        root.metrics.get("_sampling_priority_v1").copied(),
        Some(0.0),
        "the rescue must not change the sampling priority. Intake:\n{}",
        s.intake.summary()
    );
}

/// A log line over the 900 KB cap, whole or rebuilt from the pieces Lambda cuts it into, is
/// sent truncated with the Agent's marker, and the logs after it still reach the intake.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn oversized_log_is_truncated_and_later_logs_flow() {
    use fixtures::telemetry;
    const BIG: usize = 3_500_000; // under the listener's 4 MiB body limit
    const CAP: usize = 900_000; // JSON-escaped size, marker included
    const MARKER: &str = "...TRUNCATED...";

    // A debug build rebuilds and serializes the big records slowly under load.
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();
    let deadline = s
        .invoke("req-1", secs(30), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();

    // A whole text line, then a JSON record in 256 KiB pieces followed by a normal line.
    let whole = telemetry::event(10, "function", &format!("\"{}\"", "t".repeat(BIG)));
    let mut split =
        telemetry::record_pieces(&format!("{{\"k\":\"{}\"}}", "j".repeat(BIG)), 256 << 10);
    split.push(telemetry::event(20, "function", "\"after the big logs\""));
    for body in [telemetry::batch(&[whole]), telemetry::batch(&split)] {
        s.api
            .send_telemetry_raw(body, STARTUP_BUDGET)
            .await
            .unwrap();
    }
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let has_after = |r: &IntakeRequest| {
        r.path.contains(LOGS_PATH)
            && r.api_key() == Some(TEST_API_KEY)
            && r.body_text().unwrap().contains("after the big logs")
    };
    let arrived = s.intake.wait_for(1, has_after, deadline).await;

    let messages: Vec<String> = s
        .intake
        .requests_to(LOGS_PATH)
        .iter()
        .filter(|r| r.api_key() == Some(TEST_API_KEY))
        .flat_map(|r| {
            let logs: Vec<serde_json::Value> =
                serde_json::from_str(&r.body_text().unwrap()).unwrap();
            logs.into_iter()
                .map(|l| l["message"]["message"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    s.shutdown_cleanly(&mut bc).await;

    assert!(
        released,
        "the oversized logs held /next. {}",
        bc.log_tail(40)
    );
    assert!(
        arrived,
        "the log after the oversized ones never reached the intake. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    let truncated: Vec<&String> = messages.iter().filter(|m| m.ends_with(MARKER)).collect();
    assert_eq!(
        truncated.len(),
        2,
        "want the text and the stitched JSON log truncated"
    );
    assert!(
        truncated.iter().all(|m| escaped_size(m) == CAP),
        "a truncated log is not {CAP} bytes escaped"
    );
    assert!(truncated[0].starts_with("ttt") && truncated[1].starts_with("{\"k\":\"jjj"));
    assert!(
        messages.iter().all(|m| escaped_size(m) <= CAP),
        "a log over {CAP} bytes escaped reached the intake"
    );
}

/// A JSON record under the listener's 4 MiB body limit grows when its message is escaped again
/// into the intake log. A 3.5 MB record of escaped quotes serializes to about 7 MB, past the
/// 5 MiB payload limit. Before the cap it stayed at the head of the logs queue, and no later
/// log was ever sent.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn log_escaped_past_the_payload_limit_does_not_block_later_logs() {
    use fixtures::telemetry;

    // A debug build rebuilds and serializes the big records slowly under load.
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();
    let deadline = s
        .invoke("req-1", secs(30), 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();

    // `{"k":"\"\"..."}`: each `\"` in the record is `\\\"` in the intake log, twice its size.
    let record = format!("{{\"k\":\"{}\"}}", "\\\"".repeat(1_750_000));
    let mut events = telemetry::record_pieces(&record, 256 << 10);
    events.push(telemetry::event(20, "function", "\"after the big log\""));
    s.api
        .send_telemetry_raw(telemetry::batch(&events), STARTUP_BUDGET)
        .await
        .unwrap_or_else(|e| panic!("{e}. {}", bc.log_tail(40)));
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    let released = s.api.wait_for_next_calls(2, deadline).await;
    let arrived = s
        .intake
        .wait_for(
            1,
            |r| {
                r.path.contains(LOGS_PATH)
                    && r.api_key() == Some(TEST_API_KEY)
                    && r.body_text().unwrap().contains("after the big log")
            },
            deadline,
        )
        .await;
    let big_sizes: Vec<usize> = s
        .intake
        .requests_to(LOGS_PATH)
        .iter()
        .filter(|r| r.api_key() == Some(TEST_API_KEY))
        .flat_map(|r| {
            let logs: Vec<serde_json::Value> =
                serde_json::from_str(&r.body_text().unwrap()).unwrap();
            logs.into_iter()
                .filter_map(|l| l["message"]["message"].as_str().map(escaped_size))
                .filter(|&size| size > 1_000)
                .collect::<Vec<_>>()
        })
        .collect();
    s.shutdown_cleanly(&mut bc).await;

    assert!(
        released,
        "the oversized log held /next. {}",
        bc.log_tail(40)
    );
    assert!(
        arrived,
        "the log after the oversized one never reached the intake. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    assert!(
        big_sizes.len() == 1 && big_sizes[0] <= 900_000,
        "want the big log once, truncated to 900000 bytes escaped: {big_sizes:?}"
    );
}
