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
//! flushers, including the logs and proxy retries of requests that failed before the rotation, and
//! the logs and proxy flushers keep their data when the key can't be resolved.

mod fixtures;
#[path = "common/harness.rs"]
mod harness;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bottlecap::config::Config;
use bottlecap::logs::flusher::Flusher as LogsEndpointFlusher;
use bottlecap::tags::provider::Provider;
use bottlecap::traces::proxy_aggregator::{Aggregator as ProxyAggregator, ProxyRequest};
use bottlecap::traces::proxy_flusher::Flusher as ProxyFlusher;
use bottlecap::{FLUSH_RETRY_COUNT, LAMBDA_RUNTIME_SLUG};
use bytes::Bytes;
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

/// The resolver never returns a key, standing in for a secret that can't be loaded.
fn unresolvable_key_factory() -> Arc<ApiKeyFactory> {
    Arc::new(ApiKeyFactory::new_from_resolver(
        Arc::new(|| Box::pin(async { None })),
        None,
    ))
}

fn logs_flusher_with_key(
    intake: &FaultIntake,
    api_key_factory: Arc<ApiKeyFactory>,
) -> LogsEndpointFlusher {
    let config = Arc::new(Config {
        logs_config_use_compression: false,
        ..Config::default()
    });
    LogsEndpointFlusher::new(api_key_factory, intake.url(), config, client())
}

fn logs_flusher(intake: &FaultIntake) -> (LogsEndpointFlusher, Arc<Mutex<String>>) {
    let (api_key_factory, secret) = rotating_key_factory();
    (logs_flusher_with_key(intake, api_key_factory), secret)
}

fn logs_batch(text: &str) -> Option<Arc<Vec<Bytes>>> {
    Some(Arc::new(vec![Bytes::from(format!(
        r#"[{{"message":"{text}"}}]"#
    ))]))
}

fn proxy_flusher() -> (
    ProxyFlusher,
    Arc<AsyncMutex<ProxyAggregator>>,
    Arc<Mutex<String>>,
) {
    let (api_key_factory, secret) = rotating_key_factory();
    let (flusher, aggregator) = proxy_flusher_with_key(api_key_factory);
    (flusher, aggregator, secret)
}

fn proxy_flusher_with_key(
    api_key_factory: Arc<ApiKeyFactory>,
) -> (ProxyFlusher, Arc<AsyncMutex<ProxyAggregator>>) {
    let config = Arc::new(Config::default());
    let tags = Arc::new(Provider::new(
        Arc::clone(&config),
        LAMBDA_RUNTIME_SLUG.to_string(),
        &HashMap::from([(
            "function_arn".to_string(),
            "arn:aws:lambda:us-east-1:123456789012:function:test".to_string(),
        )]),
    ));
    let aggregator = Arc::new(AsyncMutex::new(ProxyAggregator::default()));
    let flusher = ProxyFlusher::new(
        api_key_factory,
        Arc::clone(&aggregator),
        tags,
        config,
        client(),
    );
    (flusher, aggregator)
}

fn proxy_request(intake: &FaultIntake, flag: &str) -> ProxyRequest {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("content-type", "application/json".parse().unwrap());
    ProxyRequest {
        headers,
        body: format!(r#"{{"exposures":[{{"flag":{{"key":"{flag}"}}}}]}}"#).into(),
        target_url: format!("{}/api/v2/exposures", intake.url()),
    }
}

/// Every attempt before the rotation fails with the old key; the retry after it must use the new
/// key.
fn assert_retry_used_rotated_key(intake: &FaultIntake, path: &str) {
    let sent = intake.requests_to(path);
    let keys: Vec<_> = sent.iter().map(IntakeRequest::api_key).collect();
    let mut expected = vec![Some(OLD_KEY); FLUSH_RETRY_COUNT];
    expected.push(Some(NEW_KEY));
    assert_eq!(keys, expected, "{}", intake.summary());
}

#[tokio::test]
async fn logs_flusher_sends_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    // Flushes the same `Flusher` twice. `LogsFlusher` clones it on every flush, which would hide
    // a cached key.
    let (flusher, secret) = logs_flusher(&intake);

    assert!(
        flusher
            .flush(logs_batch("rotation.before"))
            .await
            .is_empty(),
        "{}",
        intake.summary()
    );

    rotate(&secret).await;

    assert!(
        flusher.flush(logs_batch("rotation.after")).await.is_empty(),
        "{}",
        intake.summary()
    );

    assert_keys_rotated(&intake, "/api/v2/logs", "rotation.before", "rotation.after");
}

#[tokio::test]
async fn logs_flusher_retries_with_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Status(500)).await;
    let (flusher, secret) = logs_flusher(&intake);

    let failed = flusher.flush(logs_batch("rotation.retry")).await;
    assert_eq!(failed.len(), 1, "{}", intake.summary());

    rotate(&secret).await;
    intake.set_mode(FaultMode::Ok);

    assert!(
        flusher.flush(Some(Arc::new(failed))).await.is_empty(),
        "{}",
        intake.summary()
    );

    assert_retry_used_rotated_key(&intake, "/api/v2/logs");
}

#[tokio::test]
async fn proxy_flusher_sends_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    let (flusher, aggregator, secret) = proxy_flusher();

    aggregator
        .lock()
        .await
        .add(proxy_request(&intake, "rotation.before"));
    assert!(flusher.flush(None).await.is_none(), "{}", intake.summary());

    rotate(&secret).await;

    aggregator
        .lock()
        .await
        .add(proxy_request(&intake, "rotation.after"));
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

#[tokio::test]
async fn proxy_flusher_retries_with_the_rotated_api_key() {
    let intake = FaultIntake::start(FaultMode::Status(500)).await;
    let (flusher, aggregator, secret) = proxy_flusher();

    aggregator
        .lock()
        .await
        .add(proxy_request(&intake, "rotation.retry"));
    let failed = flusher.flush(None).await.unwrap_or_default();
    assert_eq!(failed.len(), 1, "{}", intake.summary());

    rotate(&secret).await;
    intake.set_mode(FaultMode::Ok);

    assert!(
        flusher.flush(Some(failed)).await.is_none(),
        "{}",
        intake.summary()
    );

    assert_retry_used_rotated_key(&intake, "/api/v2/exposures");
}

#[tokio::test]
async fn logs_flusher_keeps_batches_when_the_key_cannot_be_resolved() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    let flusher = logs_flusher_with_key(&intake, unresolvable_key_factory());
    let batches = logs_batch("no.key");

    let kept = flusher.flush(batches.clone()).await;
    assert_eq!(kept, *batches.unwrap());

    let kept_again = flusher.flush(Some(Arc::new(kept.clone()))).await;
    assert_eq!(kept_again, kept);

    assert!(
        intake.requests_to("/api/v2/logs").is_empty(),
        "{}",
        intake.summary()
    );
}

#[tokio::test]
async fn proxy_flusher_keeps_requests_when_the_key_cannot_be_resolved() {
    let intake = FaultIntake::start(FaultMode::Ok).await;
    let (flusher, aggregator) = proxy_flusher_with_key(unresolvable_key_factory());

    aggregator
        .lock()
        .await
        .add(proxy_request(&intake, "no.key"));
    let kept = flusher.flush(None).await.unwrap_or_default();
    assert_eq!(kept.len(), 1);

    let kept_again = flusher.flush(Some(kept)).await.unwrap_or_default();
    assert_eq!(kept_again.len(), 1);
    assert_eq!(kept_again[0].body, proxy_request(&intake, "no.key").body);

    assert!(
        intake.requests_to("/api/v2/exposures").is_empty(),
        "{}",
        intake.summary()
    );
}
