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

//! Enhanced metric contract tests: the real `bottlecap` binary against a fake
//! Extensions API. Each test asserts which enhanced metrics reach the intake.
//!
//! Every test here spawns the binary, which binds fixed ports, so each one
//! carries `#[serial_test::serial(bottlecap_ports)]` (for `cargo test`) and
//! the binary is in the `fixed-ports` nextest group.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use harness::prelude::*;

const INVOKE_DEADLINE: Duration = secs(10);
const OUT_OF_MEMORY_METRIC: &str = "aws.lambda.enhanced.out_of_memory";
const MAX_MEMORY_USED_METRIC: &str = "aws.lambda.enhanced.max_memory_used";

/// Runs one invocation with `status`, at max memory used equal to the memory size, then
/// shuts down. Returns the names of the metrics that reached the intake.
async fn metrics_for_invocation_at_memory_limit(status: &str) -> Vec<String> {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s.bottlecap().spawn();

    let deadline = s
        .invoke("req-1", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();
    s.api
        .send_telemetry(
            &[platform_runtime_done("req-1", status, true)],
            STARTUP_BUDGET,
        )
        .await
        .unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the {INVOKE_DEADLINE:?} invoke deadline. {}",
        bc.log_tail(40)
    );

    // Lambda sends `platform.report` after the extension's next `/next`.
    let mut report = platform_report("req-1");
    let record = &mut report["record"];
    record["status"] = status.into();
    record["metrics"]["maxMemoryUsedMB"] = record["metrics"]["memorySizeMB"].clone();
    s.api
        .send_telemetry(&[report], STARTUP_BUDGET)
        .await
        .unwrap();

    // The SHUTDOWN flush sends the metrics from the report.
    s.shutdown_cleanly(&mut bc).await;

    // Enhanced metrics are distributions, so they land on the sketches path.
    let metrics = s.intake.requests_to("/api/beta/sketches");
    assert!(
        metrics.iter().all(|r| r.api_key() == Some(TEST_API_KEY)),
        "a metrics payload without the API key. Intake:\n{}",
        s.intake.summary()
    );
    let names: Vec<String> = metrics
        .iter()
        .flat_map(|r| r.metric_names().unwrap())
        .collect();
    // Proves the report was processed and its metrics flushed, so a missing OOM metric
    // means the extension did not count one.
    assert!(
        names.iter().any(|n| n == MAX_MEMORY_USED_METRIC),
        "no {MAX_MEMORY_USED_METRIC} reached the intake. Intake:\n{}\n{}",
        s.intake.summary(),
        bc.log_tail(40)
    );
    names
}

/// A JVM heap can fill the memory size and keep working, so a successful invocation at the
/// memory limit is not an out-of-memory error.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn successful_invocation_at_memory_limit_sends_no_oom_metric() {
    let names = metrics_for_invocation_at_memory_limit("success").await;
    assert!(
        !names.iter().any(|n| n == OUT_OF_MEMORY_METRIC),
        "{OUT_OF_MEMORY_METRIC} sent for a successful invocation. Metrics: {names:?}"
    );
}

/// A failed invocation at the memory limit counts as out of memory. Here the runtime wrote
/// no OOM log line and reported no `Runtime.OutOfMemory` error type.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn failed_invocation_at_memory_limit_sends_oom_metric() {
    let names = metrics_for_invocation_at_memory_limit("error").await;
    assert!(
        names.iter().any(|n| n == OUT_OF_MEMORY_METRIC),
        "no {OUT_OF_MEMORY_METRIC} sent for a failed invocation at the memory limit. Metrics: {names:?}"
    );
}
