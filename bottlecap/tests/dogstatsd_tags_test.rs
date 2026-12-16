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

//! `DD_LAMBDA_CUSTOM_METRICS_DROP_TAGS`: listed keys are dropped from metrics the
//! function sends to `DogStatsD`, so the extension's value is the only one shipped.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use harness::prelude::*;
use std::net::UdpSocket;

const INVOKE_DEADLINE: Duration = secs(10);
const SKETCHES_PATH: &str = "/api/beta/sketches";
const METRIC: &str = "site.hits";
const INVOCATIONS_METRIC: &str = "aws.lambda.enhanced.invocations";

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn drop_tags_removes_metric_tag_but_not_enhanced_tags() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s
        .bottlecap()
        .envs([
            ("DD_TAGS", "website_id:ours"),
            // `cold_start` is set by the extension on enhanced metrics, which must keep it.
            (
                "DD_LAMBDA_CUSTOM_METRICS_DROP_TAGS",
                "website_id,cold_start",
            ),
        ])
        .spawn();
    let deadline = s
        .invoke("req-1", INVOKE_DEADLINE, 1, bc.startup_deadline())
        .await
        .unwrap_or_else(|| panic!("no /next poll. {}", bc.log_tail(40)));
    deliver_start(&s.api, "req-1", true).await.unwrap();
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .send_to(
            format!("{METRIC}:1|d|#website_id:theirs,route:a").as_bytes(),
            ("127.0.0.1", DOGSTATSD_UDP_PORT),
        )
        .unwrap();
    deliver_runtime_done(&s.api, "req-1", true).await.unwrap();
    assert!(
        s.api.wait_for_next_calls(2, deadline).await,
        "no second /next within the {INVOKE_DEADLINE:?} invoke deadline. {}",
        bc.log_tail(40)
    );
    // The SHUTDOWN flush sends the metric if the end-of-invocation flush ran before
    // the datagram was read.
    s.shutdown_cleanly(&mut bc).await;

    let tags_of = |name: &str| {
        s.intake
            .requests_to(SKETCHES_PATH)
            .iter()
            .filter(|r| r.api_key() == Some(TEST_API_KEY))
            .find_map(|r| r.metric_tags(name).unwrap())
            .unwrap_or_else(|| {
                panic!(
                    "no {name} reached the intake. Intake:\n{}\n{}",
                    s.intake.summary(),
                    bc.log_tail(40)
                )
            })
    };

    let tags = tags_of(METRIC);
    let website_ids: Vec<_> = tags
        .iter()
        .filter(|t| t.starts_with("website_id"))
        .collect();
    assert_eq!(website_ids, ["website_id:ours"], "tags: {tags:?}");
    assert!(tags.iter().any(|t| t == "route:a"), "tags: {tags:?}");

    let enhanced = tags_of(INVOCATIONS_METRIC);
    assert!(
        enhanced.iter().any(|t| t.starts_with("cold_start:")),
        "the drop list reached an enhanced metric: {enhanced:?}"
    );
}
