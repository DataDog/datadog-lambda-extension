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

//! `DD_TAGS_OVERRIDE_METRIC_TAGS`: a `DD_TAGS` key replaces the same key on a
//! metric that the function sends to `DogStatsD`.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use harness::prelude::*;
use std::net::UdpSocket;

const INVOKE_DEADLINE: Duration = secs(10);
const SKETCHES_PATH: &str = "/api/beta/sketches";
const METRIC: &str = "site.hits";

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(bottlecap_ports)]
async fn dd_tags_value_replaces_metric_tag() {
    let s = Scenario::start(FaultMode::Ok).await;
    let mut bc = s
        .bottlecap()
        .envs([
            ("DD_TAGS", "website_id:ours"),
            ("DD_TAGS_OVERRIDE_METRIC_TAGS", "true"),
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

    let tags = s
        .intake
        .requests_to(SKETCHES_PATH)
        .iter()
        .filter(|r| r.api_key() == Some(TEST_API_KEY))
        .find_map(|r| r.metric_tags(METRIC).unwrap())
        .unwrap_or_else(|| {
            panic!(
                "no {METRIC} reached the intake. Intake:\n{}\n{}",
                s.intake.summary(),
                bc.log_tail(40)
            )
        });
    assert!(
        tags.iter().any(|t| t == "website_id:ours") && tags.iter().any(|t| t == "route:a"),
        "missing the DD_TAGS or the metric's own tag: {tags:?}"
    );
    assert!(
        !tags.iter().any(|t| t == "website_id:theirs"),
        "the metric's website_id was not replaced: {tags:?}"
    );
}
