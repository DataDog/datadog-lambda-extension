// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use dogstatsd::api_key::ApiKeyFactory;
use libdd_common::Endpoint;
use libdd_trace_utils::{
    config_utils::trace_intake_url_prefixed,
    send_data::SendData,
    send_with_retry::{RetryBackoffType, RetryStrategy},
    trace_utils::{self},
    tracer_payload::TracerPayloadCollection,
};
use std::str::FromStr;
use std::sync::Arc;
use tokio::task::JoinSet;
use tracing::{debug, error};

use crate::FLUSH_RETRY_COUNT;
use crate::config::Config;
use crate::lifecycle::invocation::processor::S_TO_MS;
use crate::traces::http_client::HttpClient;
use crate::traces::trace_aggregator_service::AggregatorHandle;

/// Retry strategy for trace flushing using the shared `FLUSH_RETRY_COUNT`
/// with no delay between attempts. In Lambda, every millisecond of wall-clock
/// time matters, and the per-attempt request timeout already bounds how long
/// each retry can take.
fn trace_retry_strategy() -> RetryStrategy {
    RetryStrategy::new(
        u32::try_from(FLUSH_RETRY_COUNT).unwrap_or(3),
        0,
        RetryBackoffType::Constant,
        None,
    )
}

/// How a trace payload send ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendOutcome {
    Delivered,
    Retryable,
    Permanent,
}

/// Classifies a send by its final HTTP status. `None` is a network error or
/// a timeout. libdatadog returns an HTTP error status as `Ok(response)`.
fn classify(status: Option<http::StatusCode>) -> SendOutcome {
    let Some(status) = status else {
        return SendOutcome::Retryable;
    };
    match status.as_u16() {
        200..=299 => SendOutcome::Delivered,
        501 => SendOutcome::Permanent,
        408 | 425 | 429 | 500..=599 => SendOutcome::Retryable,
        _ => SendOutcome::Permanent,
    }
}

#[derive(Default)]
struct SendReport {
    delivered: usize,
    dropped: usize,
    retry: Vec<SendData>,
}

pub struct TraceFlusher {
    pub aggregator_handle: AggregatorHandle,
    pub config: Arc<Config>,
    pub api_key_factory: Arc<ApiKeyFactory>,
    /// Additional endpoints for dual-shipping traces to multiple Datadog sites.
    /// Configured via `DD_APM_ADDITIONAL_ENDPOINTS` (e.g., sending to both US and EU).
    /// Each trace batch is sent to the primary endpoint AND all additional endpoints.
    pub additional_endpoints: Vec<Endpoint>,
    http_client: HttpClient,
}

impl TraceFlusher {
    #[must_use]
    pub fn new(
        aggregator_handle: AggregatorHandle,
        config: Arc<Config>,
        api_key_factory: Arc<ApiKeyFactory>,
        http_client: HttpClient,
    ) -> Self {
        // Parse additional endpoints for dual-shipping from config.
        // Format: { "https://trace.agent.datadoghq.eu": ["api-key-1", "api-key-2"], ... }
        // Each URL + API key combination becomes a separate endpoint.
        let mut additional_endpoints: Vec<Endpoint> = Vec::new();
        for (endpoint_url, api_keys) in config.apm_additional_endpoints.clone() {
            for api_key in api_keys {
                let trace_intake_url = trace_intake_url_prefixed(&endpoint_url);
                let endpoint = Endpoint {
                    url: hyper::Uri::from_str(&trace_intake_url)
                        .expect("can't parse additional trace intake URL, exiting"),
                    api_key: Some(api_key.clone().into()),
                    timeout_ms: config.flush_timeout * S_TO_MS,
                    test_token: None,
                    use_system_resolver: false,
                };
                additional_endpoints.push(endpoint);
            }
        }

        TraceFlusher {
            aggregator_handle,
            config,
            api_key_factory,
            additional_endpoints,
            http_client,
        }
    }

    /// Flushes traces by getting every available batch on the aggregator.
    /// If `failed_traces` is provided, it will attempt to send those instead of fetching new traces.
    /// Returns any traces that failed to send and should be retried.
    pub async fn flush(&self, failed_traces: Option<Vec<SendData>>) -> Option<Vec<SendData>> {
        let Some(api_key) = self.api_key_factory.get_api_key().await else {
            error!(
                "TRACES | Failed to resolve API key, dropping aggregated data and skipping flushing."
            );
            if let Err(e) = self.aggregator_handle.clear() {
                error!("TRACES | Failed to clear aggregator data: {e}");
            }
            return None;
        };

        let http_client = &self.http_client;

        let mut failed_batch: Vec<SendData> = Vec::new();

        if let Some(traces) = failed_traces {
            // If we have traces from a previous failed attempt, try to send those first.
            if !traces.is_empty() {
                debug!(
                    "TRACES | Retrying to send {} previously failed batches",
                    traces.len()
                );
                let retry = Self::send_traces(traces, http_client.clone()).await.retry;
                if !retry.is_empty() {
                    // Still failed, return to retry later
                    return Some(retry);
                }
            }
        }

        let all_batches = match self.aggregator_handle.get_batches().await {
            Ok(v) => v,
            Err(e) => {
                error!("TRACES | Failed to fetch batches from aggregator service: {e}");
                return None;
            }
        };

        let mut batch_tasks = JoinSet::new();

        for trace_builders in all_batches {
            let traces_with_tags: Vec<_> = trace_builders
                .into_iter()
                .map(|info| {
                    let trace = info
                        .builder
                        .with_api_key(api_key.as_str())
                        .with_retry_strategy(trace_retry_strategy())
                        .build();
                    (trace, info.header_tags)
                })
                .collect();

            // Send to ADDITIONAL endpoints for dual-shipping.
            // Construct separate SendData objects per endpoint by cloning the inner
            // V07 payload data (TracerPayload is Clone, but SendData is not).
            for endpoint in self.additional_endpoints.clone() {
                let additional_traces: Vec<_> = traces_with_tags
                    .iter()
                    .filter_map(|(trace, tags)| match trace.get_payloads() {
                        TracerPayloadCollection::V07(payloads) => {
                            let mut send_data = SendData::new(
                                trace.len(),
                                TracerPayloadCollection::V07(payloads.clone()),
                                tags.to_tracer_header_tags(),
                                &endpoint,
                            );
                            send_data.set_retry_strategy(trace_retry_strategy());
                            Some(send_data)
                        }
                        // All payloads in the extension are V07 (produced by
                        // collect_pb_trace_chunks), so this branch is unreachable.
                        _ => None,
                    })
                    .collect();
                let client_clone = http_client.clone();
                batch_tasks.spawn(async move {
                    Self::send_traces(additional_traces, client_clone)
                        .await
                        .retry
                });
            }

            // Send to PRIMARY endpoint (moves traces into the task).
            let traces: Vec<_> = traces_with_tags.into_iter().map(|(t, _)| t).collect();
            let client_clone = http_client.clone();
            batch_tasks.spawn(async move { Self::send_traces(traces, client_clone).await.retry });
        }
        // Collect failed traces from all endpoints (primary + additional).
        while let Some(result) = batch_tasks.join_next().await {
            if let Ok(mut failed) = result {
                failed_batch.append(&mut failed);
            }
        }

        if !failed_batch.is_empty() {
            return Some(failed_batch);
        }

        None
    }

    /// Sends traces to the Datadog intake endpoint using the provided HTTP client.
    ///
    /// Each `SendData` is sent to its own configured target endpoint. The report
    /// holds only the payloads that failed with a retryable error.
    async fn send_traces(traces: Vec<SendData>, http_client: HttpClient) -> SendReport {
        let mut report = SendReport::default();
        if traces.is_empty() {
            return report;
        }
        let start = tokio::time::Instant::now();
        let coalesced_traces = trace_utils::coalesce_send_data(traces);
        tokio::task::yield_now().await;
        debug!("TRACES | Flushing {} traces", coalesced_traces.len());

        let mut last_retryable = String::new();
        let mut last_permanent = String::new();
        for trace in coalesced_traces {
            let result = trace.send(&http_client).await;
            let status = result.last_result.as_ref().ok().map(http::Response::status);
            match classify(status) {
                SendOutcome::Delivered => {
                    report.delivered += 1;
                    debug!(
                        "TRACES | Successfully sent trace ({} attempts, {} bytes)",
                        result.requests_count, result.bytes_sent,
                    );
                }
                SendOutcome::Retryable => {
                    last_retryable = match &result.last_result {
                        Ok(response) => response.status().to_string(),
                        Err(e) => format!("{e:?}"),
                    };
                    report.retry.push(trace);
                }
                SendOutcome::Permanent => {
                    last_permanent = status.map(|s| s.to_string()).unwrap_or_default();
                    report.dropped += 1;
                }
            }
        }

        if !report.retry.is_empty() {
            error!(
                "TRACES | {} payloads failed with a retryable error, last: {last_retryable}",
                report.retry.len()
            );
        }
        if report.dropped > 0 {
            error!(
                "TRACES | Dropped {} payloads on a permanent intake error, last: {last_permanent}",
                report.dropped
            );
        }
        debug!(
            "TRACES | Sent {} payloads in {} ms",
            report.delivered,
            start.elapsed().as_millis()
        );
        report
    }
}

#[cfg(test)]
mod tests {
    use crate::traces::http_client::create_client;
    use crate::traces::trace_flusher::{SendOutcome, TraceFlusher, classify, trace_retry_strategy};
    use httpmock::prelude::*;
    use libdd_common::Endpoint;
    use libdd_trace_protobuf::pb;
    use libdd_trace_utils::{
        send_data::SendData, trace_utils::TracerHeaderTags, tracer_payload::TracerPayloadCollection,
    };
    use std::str::FromStr;

    const PATH: &str = "/api/v0.2/traces";

    fn send_data(url: &str) -> SendData {
        let endpoint = Endpoint {
            url: hyper::Uri::from_str(url).expect("valid URI"),
            api_key: Some("test-api-key".into()),
            timeout_ms: 2_000,
            test_token: None,
            use_system_resolver: false,
        };
        let mut data = SendData::new(
            1,
            TracerPayloadCollection::V07(vec![pb::TracerPayload::default()]),
            TracerHeaderTags::default(),
            &endpoint,
        );
        data.set_retry_strategy(trace_retry_strategy());
        data
    }

    fn intake(status: u16) -> MockServer {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path(PATH);
            then.status(status);
        });
        server
    }

    #[test]
    fn classify_follows_retry_classes() {
        let cases = [
            (Some(200), SendOutcome::Delivered),
            (Some(202), SendOutcome::Delivered),
            (Some(408), SendOutcome::Retryable),
            (Some(425), SendOutcome::Retryable),
            (Some(429), SendOutcome::Retryable),
            (Some(500), SendOutcome::Retryable),
            (Some(503), SendOutcome::Retryable),
            (Some(501), SendOutcome::Permanent),
            (Some(400), SendOutcome::Permanent),
            (Some(401), SendOutcome::Permanent),
            (Some(403), SendOutcome::Permanent),
            (Some(413), SendOutcome::Permanent),
            (None, SendOutcome::Retryable),
        ];
        for (code, expected) in cases {
            let status = code.map(|c| http::StatusCode::from_u16(c).expect("valid code"));
            assert_eq!(classify(status), expected, "status {code:?}");
        }
    }

    #[tokio::test]
    async fn redrives_only_the_payload_that_got_a_503() {
        let ok = intake(202);
        let failing = intake(503);
        let client = create_client(None, None, false).expect("client should build");

        let report = TraceFlusher::send_traces(
            vec![send_data(&ok.url(PATH)), send_data(&failing.url(PATH))],
            client,
        )
        .await;

        assert_eq!(report.delivered, 1);
        assert_eq!(report.dropped, 0);
        assert_eq!(report.retry.len(), 1);
        assert_eq!(
            report.retry[0].get_target().url.to_string(),
            failing.url(PATH)
        );
    }

    #[tokio::test]
    async fn retryable_and_permanent_statuses() {
        let client = create_client(None, None, false).expect("client should build");
        for (status, delivered, dropped, retry) in [
            (200, 1, 0, 0),
            (202, 1, 0, 0),
            (429, 0, 0, 1),
            (400, 0, 1, 0),
            (403, 0, 1, 0),
        ] {
            let server = intake(status);
            let report =
                TraceFlusher::send_traces(vec![send_data(&server.url(PATH))], client.clone()).await;
            assert_eq!(report.delivered, delivered, "status {status}");
            assert_eq!(report.dropped, dropped, "status {status}");
            assert_eq!(report.retry.len(), retry, "status {status}");
        }
    }

    #[tokio::test]
    async fn network_error_is_retryable() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        let client = create_client(None, None, false).expect("client should build");

        let report = TraceFlusher::send_traces(
            vec![send_data(&format!("http://127.0.0.1:{port}{PATH}"))],
            client,
        )
        .await;

        assert_eq!(report.delivered, 0);
        assert_eq!(report.retry.len(), 1);
    }
}
