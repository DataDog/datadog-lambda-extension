use crate::FLUSH_RETRY_COUNT;
use crate::config;
use crate::logs::aggregator_service::AggregatorHandle;
use bytes::Bytes;
use dogstatsd::api_key::ApiKeyFactory;
use futures::future::join_all;
use hyper::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use std::{io::Write, sync::Arc};
use thiserror::Error as ThisError;
use tokio::{sync::OnceCell, task::JoinSet};
use tracing::{debug, error};
use zstd::stream::write::Encoder;

#[derive(ThisError, Debug)]
#[error("{message}")]
pub struct FailedRequestError {
    pub message: String,
}

/// A logs batch that failed to send. It is kept unbuilt so the retry gets the API key current
/// at that time.
#[derive(Debug)]
pub struct LogsRetryBatch {
    /// Index of the flusher in the logs flushers vector.
    pub flusher_id: usize,
    /// The (compressed) batch that failed to send.
    pub body: Bytes,
}

#[derive(Debug, Clone)]
pub struct Flusher {
    client: reqwest::Client,
    endpoint: String,
    config: Arc<config::Config>,
    api_key_factory: Arc<ApiKeyFactory>,
    // Shared with clones: `LogsFlusher::flush` clones each flusher.
    headers: Arc<OnceCell<HeaderMap>>,
    invalid_api_key_logged: Arc<AtomicBool>,
}

impl Flusher {
    #[must_use]
    pub fn new(
        api_key_factory: Arc<ApiKeyFactory>,
        endpoint: String,
        config: Arc<config::Config>,
        client: reqwest::Client,
    ) -> Self {
        Flusher {
            client,
            endpoint,
            config,
            api_key_factory,
            headers: Arc::new(OnceCell::new()),
            invalid_api_key_logged: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the batches that failed to send and should be retried.
    pub async fn flush(&self, batches: Option<Arc<Vec<Bytes>>>) -> Vec<Bytes> {
        let Some(api_key) = self.api_key_factory.get_api_key().await else {
            error!("LOGS | Skipping flushing: Failed to resolve API key, will retry later");
            return batches
                .map(|b| {
                    b.iter()
                        .filter(|batch| !batch.is_empty())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
        };
        let Ok(mut api_key_header) = HeaderValue::from_str(&api_key) else {
            // Log once: this runs per flush, and the log line comes back as a log.
            if !self.invalid_api_key_logged.swap(true, Ordering::Relaxed) {
                error!("LOGS | Skipping flushing: The API key is not a valid header value");
            }
            return vec![];
        };
        api_key_header.set_sensitive(true);

        let mut set = JoinSet::new();

        if let Some(logs_batches) = batches {
            for batch in logs_batches.iter() {
                if batch.is_empty() {
                    continue;
                }
                let req = self.create_request(batch.clone(), &api_key_header).await;
                let batch = batch.clone();
                set.spawn(async move { (Self::send(req).await, batch) });
            }
        }

        let mut failed_batches = Vec::new();
        // A `FailedRequestError` is a bounded retry exhaustion and the batch must be re-queued
        // for the next cycle. Any other error is one that retrying won't fix.
        for (result, batch) in set.join_all().await {
            if let Err(e) = result {
                if e.is::<FailedRequestError>() {
                    failed_batches.push(batch);
                    debug!("LOGS | Failed to send request after retries, will retry later");
                } else {
                    debug!("LOGS | Failed to send request: {}", e);
                }
            }
        }
        failed_batches
    }

    async fn create_request(&self, data: Bytes, api_key: &HeaderValue) -> reqwest::RequestBuilder {
        let url = if self.config.observability_pipelines_worker_logs_enabled {
            self.endpoint.clone()
        } else {
            format!("{}/api/v2/logs", self.endpoint)
        };
        let mut headers = self.get_headers().await.clone();
        headers.insert("DD-API-KEY", api_key.clone());
        self.client
            .post(&url)
            .timeout(std::time::Duration::from_secs(self.config.flush_timeout))
            .headers(headers)
            .body(data)
    }

    async fn send(req: reqwest::RequestBuilder) -> Result<(), Box<dyn Error + Send>> {
        let mut attempts = 0;

        loop {
            let time = Instant::now();
            attempts += 1;
            let Some(cloned_req) = req.try_clone() else {
                return Err(Box::new(std::io::Error::other("can't clone")));
            };
            let resp = cloned_req.send().await;
            let elapsed = time.elapsed();

            match resp {
                Ok(resp) => {
                    let status = resp.status();
                    // Drain the body to allow connection reuse, but do not capture
                    // or log it: log intakes can echo back the submitted log payload,
                    // which may contain sensitive customer data.
                    let _ = resp.text().await;
                    if status == StatusCode::FORBIDDEN {
                        // Access denied. Stop retrying.
                        error!(
                            "LOGS | Request was denied by Datadog: Access denied. Please verify that your API key is valid."
                        );
                        return Ok(());
                    }
                    if status.is_success() {
                        return Ok(());
                    }
                    if attempts >= FLUSH_RETRY_COUNT {
                        // Non-success HTTP response (e.g. 4xx/5xx from an OPW or
                        // intake under load) — surface the request for later retry
                        // instead of looping unbounded against a degraded endpoint.
                        error!(
                            "LOGS | Failed to send request after {} ms and {} attempts: status {status}",
                            elapsed.as_millis(),
                            attempts,
                        );
                        return Err(Box::new(FailedRequestError {
                            message: format!(
                                "LOGS | Failed after {attempts} attempts: status {status}"
                            ),
                        }));
                    }
                }
                Err(e) => {
                    if attempts >= FLUSH_RETRY_COUNT {
                        // After 3 failed attempts, return an error that marks the batch for
                        // later retry
                        error!(
                            "LOGS | Failed to send request after {} ms and {} attempts: {:?}",
                            elapsed.as_millis(),
                            attempts,
                            e
                        );
                        return Err(Box::new(FailedRequestError {
                            message: format!("LOGS | Failed after {attempts} attempts: {e}"),
                        }));
                    }
                }
            }
        }
    }

    /// The API key is not cached because `DD_API_KEY_SECRET_RELOAD_INTERVAL` can change it.
    async fn get_headers(&self) -> &HeaderMap {
        self.headers
            .get_or_init(move || async move {
                let mut headers = HeaderMap::new();
                if !self.config.observability_pipelines_worker_logs_enabled {
                    headers.insert(
                        "DD-PROTOCOL",
                        "agent-json".parse().expect("failed to parse header"),
                    );
                }
                headers.insert(
                    "Content-Type",
                    "application/json".parse().expect("failed to parse header"),
                );

                if self.config.logs_config_use_compression
                    && !self.config.observability_pipelines_worker_logs_enabled
                {
                    headers.insert(
                        "Content-Encoding",
                        "zstd".parse().expect("failed to parse header"),
                    );
                }
                headers
            })
            .await
    }
}

#[allow(clippy::module_name_repetitions)]
#[derive(Clone)]
pub struct LogsFlusher {
    config: Arc<config::Config>,
    pub flushers: Vec<Flusher>,
    aggregator_handle: AggregatorHandle,
}

impl LogsFlusher {
    pub fn new(
        api_key_factory: Arc<ApiKeyFactory>,
        aggregator_handle: AggregatorHandle,
        config: Arc<config::Config>,
        client: reqwest::Client,
    ) -> Self {
        let mut flushers = Vec::new();

        let endpoint = if config.observability_pipelines_worker_logs_enabled {
            if config.observability_pipelines_worker_logs_url.is_empty() {
                error!("LOGS | Observability Pipelines Worker URL is empty");
            }
            config.observability_pipelines_worker_logs_url.clone()
        } else {
            config.logs_config_logs_dd_url.clone()
        };

        // An empty URL means the site is invalid, which `get_config` logged already.
        if !endpoint.is_empty() {
            flushers.push(Flusher::new(
                Arc::clone(&api_key_factory),
                endpoint,
                config.clone(),
                client.clone(),
            ));
        }

        // Create flushers for additional endpoints
        for endpoint in &config.logs_config_additional_endpoints {
            let endpoint_url = format!("https://{}:{}", endpoint.host, endpoint.port);
            let additional_api_key_factory =
                Arc::new(ApiKeyFactory::new(endpoint.api_key.clone().as_str()));
            flushers.push(Flusher::new(
                additional_api_key_factory,
                endpoint_url,
                config.clone(),
                client.clone(),
            ));
        }

        LogsFlusher {
            config,
            flushers,
            aggregator_handle,
        }
    }

    pub async fn flush(&self, retry_batch: Option<LogsRetryBatch>) -> Vec<LogsRetryBatch> {
        // If retry_batch is provided, only resend that batch through the flusher it came from
        if let Some(retry) = retry_batch {
            let Some(flusher) = self.flushers.get(retry.flusher_id) else {
                return Vec::new();
            };
            return flusher
                .flush(Some(Arc::new(vec![retry.body])))
                .await
                .into_iter()
                .map(|body| LogsRetryBatch {
                    flusher_id: retry.flusher_id,
                    body,
                })
                .collect();
        }

        let logs_batches = Arc::new({
            match self.aggregator_handle.get_batches().await {
                Ok(batches) => batches
                    .into_iter()
                    .map(|batch| Bytes::from(self.compress(batch)))
                    .collect(),
                Err(e) => {
                    debug!("Failed to flush from aggregator: {}", e);
                    Vec::new()
                }
            }
        });

        // Send batches to each flusher
        let futures = self
            .flushers
            .iter()
            .enumerate()
            .map(|(flusher_id, flusher)| {
                let batches = Arc::clone(&logs_batches);
                let flusher = flusher.clone();
                async move {
                    flusher
                        .flush(Some(batches))
                        .await
                        .into_iter()
                        .map(|body| LogsRetryBatch { flusher_id, body })
                        .collect::<Vec<_>>()
                }
            });

        join_all(futures).await.into_iter().flatten().collect()
    }

    fn compress(&self, data: Vec<u8>) -> Vec<u8> {
        if !self.config.logs_config_use_compression
            || self.config.observability_pipelines_worker_logs_enabled
        {
            return data;
        }

        match self.encode(&data) {
            Ok(compressed_data) => compressed_data,
            Err(e) => {
                debug!("LOGS | Failed to compress data: {}", e);
                data
            }
        }
    }

    fn encode(&self, data: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut encoder = Encoder::new(Vec::new(), self.config.logs_config_compression_level)?;
        encoder.write_all(data)?;
        encoder.finish().map_err(|e| Box::new(e) as Box<dyn Error>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn build_request(server: &MockServer, timeout: Duration) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(server.url("/api/v2/logs"))
            .timeout(timeout)
            .body("test")
    }

    #[tokio::test]
    async fn flush_skips_invalid_api_key_and_logs_once() {
        let flusher = Flusher::new(
            Arc::new(ApiKeyFactory::new("api-key\r\n")),
            "http://127.0.0.1:1".to_string(),
            Arc::new(config::Config::default()),
            reqwest::Client::new(),
        );
        // `LogsFlusher::flush` works on a clone, so the clone must share the state.
        let failed = flusher
            .clone()
            .flush(Some(Arc::new(vec![Bytes::from_static(b"batch")])))
            .await;
        assert!(failed.is_empty());
        assert!(flusher.invalid_api_key_logged.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn send_returns_ok_on_success() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/api/v2/logs");
            then.status(200);
        });

        let result = Flusher::send(build_request(&server, Duration::from_secs(2))).await;

        assert!(result.is_ok(), "2xx response should return Ok immediately");
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn send_returns_ok_on_forbidden_without_retry() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/api/v2/logs");
            then.status(403);
        });

        let result = Flusher::send(build_request(&server, Duration::from_secs(2))).await;

        assert!(
            result.is_ok(),
            "403 is permanent (bad API key) — drop, do not retry"
        );
        mock.assert_hits(1);
    }

    /// Regression test for SLES-2843: a persistent non-success, non-403 status
    /// (e.g. 500 from an OPW under load) must respect `FLUSH_RETRY_COUNT`
    /// instead of looping unbounded and hammering the endpoint.
    #[tokio::test]
    async fn send_bounds_retries_on_non_success_status() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/api/v2/logs");
            then.status(500);
        });

        // Bound the test so the buggy (unbounded) implementation fails fast
        // instead of hanging the suite.
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            Flusher::send(build_request(&server, Duration::from_secs(2))),
        )
        .await
        .expect("send must respect FLUSH_RETRY_COUNT and not loop forever on non-success");

        assert!(
            result.is_err(),
            "send should return Err after exhausting retries on persistent 5xx"
        );
        mock.assert_hits(FLUSH_RETRY_COUNT);
    }

    #[tokio::test]
    async fn send_bounds_retries_on_4xx_status() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/api/v2/logs");
            then.status(404);
        });

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            Flusher::send(build_request(&server, Duration::from_secs(2))),
        )
        .await
        .expect("send must respect FLUSH_RETRY_COUNT on 4xx (e.g. misrouted OPW URL)");

        assert!(
            result.is_err(),
            "persistent 4xx should bound at FLUSH_RETRY_COUNT"
        );
        mock.assert_hits(FLUSH_RETRY_COUNT);
    }

    #[tokio::test]
    async fn send_bounds_retries_on_transport_error() {
        let server = MockServer::start();
        // Server holds the response longer than the client timeout so every
        // attempt resolves to a reqwest timeout error (the `Err` branch).
        let mock = server.mock(|when, then| {
            when.method(POST).path("/api/v2/logs");
            then.status(200).delay(Duration::from_secs(5));
        });

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            Flusher::send(build_request(&server, Duration::from_millis(50))),
        )
        .await
        .expect("send must respect FLUSH_RETRY_COUNT on transport errors");

        assert!(
            result.is_err(),
            "send should return Err after exhausting retries on transport timeout"
        );
        mock.assert_hits(FLUSH_RETRY_COUNT);
    }

    /// Gap #2: when a transient failure clears, the loop must actually retry
    /// and succeed — not treat the first non-2xx as a permanent failure.
    /// Without this test, a refactor that early-returns on the first failed
    /// status would still pass the bounded-retry tests above.
    ///
    /// Uses an axum-based stateful mock because httpmock 0.7 matchers cannot
    /// capture state (their predicate type is `fn`, not `Fn`).
    #[tokio::test]
    async fn send_succeeds_on_retry_after_transient_failure() {
        use axum::{Router, http::StatusCode, routing::post};
        use std::sync::atomic::AtomicUsize;

        let counter = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/api/v2/logs",
            post({
                let counter = Arc::clone(&counter);
                move || {
                    let counter = Arc::clone(&counter);
                    async move {
                        // First attempt → 500 (transient), all later attempts → 200.
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            StatusCode::INTERNAL_SERVER_ERROR
                        } else {
                            StatusCode::OK
                        }
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test should be able to bind a local port");
        let addr = listener
            .local_addr()
            .expect("bound listener should have a local addr");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("test server should run cleanly");
        });

        let req = reqwest::Client::new()
            .post(format!("http://{addr}/api/v2/logs"))
            .timeout(Duration::from_secs(2))
            .body("test");

        let result = Flusher::send(req).await;

        assert!(
            result.is_ok(),
            "send must retry past a transient failure and succeed on a later attempt"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "expected exactly one failed attempt + one successful retry"
        );
    }

    /// Gap #1: after retry exhaustion, the error must be a `FailedRequestError`
    /// so `Flusher::flush` re-queues the batch for the next flush cycle.
    #[tokio::test]
    async fn send_returns_failed_request_error_after_retry_exhaustion() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/api/v2/logs");
            then.status(500);
        });

        let err = tokio::time::timeout(
            Duration::from_secs(3),
            Flusher::send(build_request(&server, Duration::from_secs(2))),
        )
        .await
        .expect("send must terminate")
        .expect_err("expected Err after retry exhaustion");

        assert!(
            err.is::<FailedRequestError>(),
            "error must be a FailedRequestError so flush() can re-queue the batch"
        );
    }

    /// Codex P1 (PR #1220): verifies that `Flusher::flush` actually re-queues
    /// failed requests for the next flush cycle. The earlier dead-code path
    /// in `flush` swallowed every `FailedRequestError` so the bounded retries
    /// in `send` would silently drop data on persistent endpoint failures.
    #[tokio::test]
    async fn flush_redrives_failed_requests_after_retry_exhaustion() {
        use crate::config::Config;

        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/api/v2/logs");
            then.status(500);
        });

        let api_key_factory = Arc::new(ApiKeyFactory::new("test-key"));
        let config = Arc::new(Config {
            logs_config_use_compression: false,
            ..Config::default()
        });
        let flusher = Flusher::new(
            api_key_factory,
            server.url(""),
            config,
            reqwest::Client::new(),
        );

        let batches = Some(Arc::new(vec![Bytes::from_static(b"test-batch")]));

        let failed = tokio::time::timeout(Duration::from_secs(5), flusher.flush(batches))
            .await
            .expect("flush must terminate within bounded retries");

        assert_eq!(
            failed,
            vec![Bytes::from_static(b"test-batch")],
            "after retry exhaustion, the failed batch must be returned intact for redrive on the next flush cycle"
        );
        mock.assert_hits(FLUSH_RETRY_COUNT);
    }
}
