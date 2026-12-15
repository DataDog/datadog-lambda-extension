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

//! A rotated API key (`DD_API_KEY_SECRET_RELOAD_INTERVAL`) reaches the metrics, logs and proxy
//! flushers.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bottlecap::LAMBDA_RUNTIME_SLUG;
use bottlecap::config::Config;
use bottlecap::logs::flusher::Flusher as LogsEndpointFlusher;
use bottlecap::tags::provider::Provider;
use bottlecap::traces::proxy_aggregator::{Aggregator as ProxyAggregator, ProxyRequest};
use bottlecap::traces::proxy_flusher::Flusher as ProxyFlusher;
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
use tokio::sync::Mutex as AsyncMutex;

const OLD_KEY: &str = "0000000000000000000000000000000a";
const NEW_KEY: &str = "0000000000000000000000000000000b";

const RELOAD_INTERVAL: Duration = ms(100);

/// The resolver returns whatever the returned secret holds, standing in for a rotated Secrets
/// Manager secret.
fn rotating_key_factory() -> (Arc<ApiKeyFactory>, Arc<Mutex<String>>) {
    let secret = Arc::new(Mutex::new(OLD_KEY.to_string()));
    let resolver_secret = Arc::clone(&secret);
    let factory = ApiKeyFactory::new_from_resolver(
        Arc::new(move || {
            let key = resolver_secret.lock().unwrap().clone();
            Box::pin(async move { Some(key) })
        }),
        Some(RELOAD_INTERVAL),
    );
    (Arc::new(factory), secret)
}

/// The reload is lazy and time-based, so the test has to wait out the interval.
async fn rotate(secret: &Mutex<String>) {
    *secret.lock().unwrap() = NEW_KEY.to_string();
    tokio::time::sleep(RELOAD_INTERVAL + ms(150)).await;
}

fn client() -> reqwest::Client {
    create_reqwest_client_builder()
        .expect("client builder")
        .no_proxy()
        .build()
        .expect("client")
}

fn assert_keys_rotated(intake: &FaultIntake, path: &str, before: &str, after: &str) {
    let sent = intake.requests_to(path);
    let keys: Vec<_> = sent.iter().map(IntakeRequest::api_key).collect();
    assert_eq!(
        keys,
        vec![Some(OLD_KEY), Some(NEW_KEY)],
        "{}",
        intake.summary()
    );
    assert!(sent[0].body_text().unwrap().contains(before));
    assert!(sent[1].body_text().unwrap().contains(after));
}

#[tokio::test]
async fn metrics_flusher_sends_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    let (aggr_service, aggr_handle) =
        AggregatorService::new(SortedTags::parse("env:test").unwrap(), CONTEXTS)
            .expect("aggregator service");
    tokio::spawn(aggr_service.run());

    let (api_key_factory, secret) = rotating_key_factory();
    let url_override = MetricsIntakeUrlPrefixOverride::maybe_new(
        None,
        Some(DdDdUrl::new(intake.url()).expect("intake url")),
    );
    let flusher = MetricsFlusher::new(MetricsFlusherConfig {
        api_key_factory,
        aggregator_handle: aggr_handle.clone(),
        metrics_intake_url_prefix: MetricsIntakeUrlPrefix::new(None, url_override)
            .expect("metrics intake url"),
        client: client(),
        retry_strategy: RetryStrategy::Immediate(1),
        compression_level: 6,
    });

    aggr_handle
        .insert_batch(vec![parse("rotation.before:1|c").unwrap()])
        .unwrap();
    assert!(flusher.flush().await.is_none(), "{}", intake.summary());

    rotate(&secret).await;

    aggr_handle
        .insert_batch(vec![parse("rotation.after:1|c").unwrap()])
        .unwrap();
    assert!(flusher.flush().await.is_none(), "{}", intake.summary());

    assert_keys_rotated(
        &intake,
        "/api/v2/series",
        "rotation.before",
        "rotation.after",
    );
}

#[tokio::test]
async fn logs_flusher_sends_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    let config = Arc::new(Config {
        logs_config_use_compression: false,
        ..Config::default()
    });
    let (api_key_factory, secret) = rotating_key_factory();
    // Flushes the same `Flusher` twice. `LogsFlusher` clones it on every flush, which would hide
    // a cached key.
    let flusher = LogsEndpointFlusher::new(api_key_factory, intake.url(), config, client());
    let batch = |text: &str| {
        Some(Arc::new(vec![
            format!(r#"[{{"message":"{text}"}}]"#).into_bytes(),
        ]))
    };

    assert!(
        flusher.flush(batch("rotation.before")).await.is_empty(),
        "{}",
        intake.summary()
    );

    rotate(&secret).await;

    assert!(
        flusher.flush(batch("rotation.after")).await.is_empty(),
        "{}",
        intake.summary()
    );

    assert_keys_rotated(&intake, "/api/v2/logs", "rotation.before", "rotation.after");
}

#[tokio::test]
async fn proxy_flusher_sends_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    let config = Arc::new(Config {
        api_key: OLD_KEY.to_string(),
        site: "datadoghq.com".to_string(),
        ..Config::default()
    });
    let tags = Arc::new(Provider::new(
        Arc::clone(&config),
        LAMBDA_RUNTIME_SLUG.to_string(),
        &HashMap::from([(
            "function_arn".to_string(),
            "arn:aws:lambda:us-east-1:123456789012:function:test".to_string(),
        )]),
    ));
    let aggregator = Arc::new(AsyncMutex::new(ProxyAggregator::default()));
    let (api_key_factory, secret) = rotating_key_factory();
    let flusher = ProxyFlusher::new(
        api_key_factory,
        Arc::clone(&aggregator),
        tags,
        Arc::clone(&config),
        client(),
    );

    let request = |flag: &str| {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        ProxyRequest {
            headers,
            body: format!(r#"{{"exposures":[{{"flag":{{"key":"{flag}"}}}}]}}"#).into(),
            target_url: format!("{}/api/v2/exposures", intake.url()),
        }
    };

    aggregator.lock().await.add(request("rotation.before"));
    assert!(flusher.flush(None).await.is_none(), "{}", intake.summary());

    rotate(&secret).await;

    aggregator.lock().await.add(request("rotation.after"));
    assert!(flusher.flush(None).await.is_none(), "{}", intake.summary());

    assert_keys_rotated(
        &intake,
        "/api/v2/exposures",
        "rotation.before",
        "rotation.after",
    );
    for sent in intake.requests_to("/api/v2/exposures") {
        assert_eq!(
            sent.header("X-Datadog-Additional-Tags"),
            Some("_dd.origin:lambda;functionname:test")
        );
    }
}
