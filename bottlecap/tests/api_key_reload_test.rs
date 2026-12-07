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

//! A rotated API key (`DD_API_KEY_SECRET_RELOAD_INTERVAL`) reaches the metrics flusher.
//!
//! The `ApiKeyFactory` re-resolves the key once the reload interval has elapsed. The test
//! flushes, rotates the key, waits out the reload interval, flushes again, and checks the
//! `DD-API-KEY` the intake received.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use std::sync::{Arc, Mutex};

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use dogstatsd::aggregator::AggregatorService;
use dogstatsd::api_key::ApiKeyFactory;
use dogstatsd::constants::CONTEXTS;
use dogstatsd::datadog::{
    DdDdUrl, MetricsIntakeUrlPrefix, MetricsIntakeUrlPrefixOverride, RetryStrategy,
};
use dogstatsd::flusher::{Flusher as MetricsFlusher, FlusherConfig as MetricsFlusherConfig};
use dogstatsd::metric::{SortedTags, parse};
use harness::prelude::*;

const OLD_KEY: &str = "0000000000000000000000000000000a";
const NEW_KEY: &str = "0000000000000000000000000000000b";

/// How soon the factory may re-resolve the key.
const RELOAD_INTERVAL: Duration = ms(100);

#[tokio::test]
async fn metrics_flusher_sends_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    let (aggr_service, aggr_handle) =
        AggregatorService::new(SortedTags::parse("env:test").unwrap(), CONTEXTS)
            .expect("aggregator service");
    tokio::spawn(aggr_service.run());

    // The resolver returns whatever `secret` holds, standing in for a rotated Secrets Manager
    // secret.
    let secret = Arc::new(Mutex::new(OLD_KEY.to_string()));
    let resolver_secret = Arc::clone(&secret);
    let api_key_factory = Arc::new(ApiKeyFactory::new_from_resolver(
        Arc::new(move || {
            let key = resolver_secret.lock().unwrap().clone();
            Box::pin(async move { Some(key) })
        }),
        Some(RELOAD_INTERVAL),
    ));

    let url_override = MetricsIntakeUrlPrefixOverride::maybe_new(
        None,
        Some(DdDdUrl::new(intake.url()).expect("intake url")),
    );
    let flusher = MetricsFlusher::new(MetricsFlusherConfig {
        api_key_factory,
        aggregator_handle: aggr_handle.clone(),
        metrics_intake_url_prefix: MetricsIntakeUrlPrefix::new(None, url_override)
            .expect("metrics intake url"),
        client: create_reqwest_client_builder()
            .expect("client builder")
            .no_proxy()
            .build()
            .expect("client"),
        retry_strategy: RetryStrategy::Immediate(1),
        compression_level: 6,
    });

    aggr_handle
        .insert_batch(vec![parse("rotation.before:1|c").unwrap()])
        .unwrap();
    assert!(flusher.flush().await.is_none(), "{}", intake.summary());

    // The reload is lazy and time-based, so the test has to wait out the interval.
    *secret.lock().unwrap() = NEW_KEY.to_string();
    tokio::time::sleep(RELOAD_INTERVAL + ms(150)).await;

    aggr_handle
        .insert_batch(vec![parse("rotation.after:1|c").unwrap()])
        .unwrap();
    assert!(flusher.flush().await.is_none(), "{}", intake.summary());

    let sent = intake.requests_to("/api/v2/series");
    let keys: Vec<_> = sent.iter().map(IntakeRequest::api_key).collect();
    assert_eq!(
        keys,
        vec![Some(OLD_KEY), Some(NEW_KEY)],
        "{}",
        intake.summary()
    );
    assert!(sent[0].body_text().unwrap().contains("rotation.before"));
    assert!(sent[1].body_text().unwrap().contains("rotation.after"));
}
