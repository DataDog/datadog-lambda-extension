//! `FlushingService` for coordinating flush operations across multiple flusher types.

use std::{sync::Arc, time::Duration};

use tracing::{debug, error};

use dogstatsd::{
    aggregator::{AggregatorHandle as MetricsAggregatorHandle, FlushResponse},
    flusher::Flusher as MetricsFlusher,
};

use crate::flushing::handles::{FlushHandles, MetricsRetryBatch};
use crate::logs::flusher::LogsFlusher;
use crate::traces::{
    proxy_flusher::Flusher as ProxyFlusher, stats_flusher::StatsFlusher,
    trace_agent::IngestBarrier, trace_flusher::TraceFlusher,
};

/// Normally the wait takes microseconds. The limit keeps sustained ingest from delaying `/next`.
const INGEST_BARRIER_TIMEOUT: Duration = Duration::from_millis(100);

/// Service for coordinating flush operations across all flusher types.
///
/// This service provides a unified interface for:
/// - Spawning non-blocking flush tasks
/// - Awaiting pending flush handles with retry logic
/// - Performing blocking flushes (spawn + await)
pub struct FlushingService {
    // Flushers
    logs_flusher: LogsFlusher,
    trace_flusher: Arc<TraceFlusher>,
    stats_flusher: Arc<StatsFlusher>,
    proxy_flusher: Arc<ProxyFlusher>,
    metrics_flushers: Arc<Vec<MetricsFlusher>>,

    /// Optional extension-side DSM processor. When present, its aggregated
    /// pipeline-stats payload is drained into the proxy aggregator immediately
    /// before each proxy flush. `None` unless `DD_DATA_STREAMS_ENABLED` is set.
    dsm_processor: Option<Arc<crate::traces::data_streams::DsmProcessor>>,

    // Metrics aggregator handle for getting data to flush
    metrics_aggr_handle: MetricsAggregatorHandle,

    /// Lets a blocking flush wait for traces and stats still queued for the aggregators.
    ingest_barrier: IngestBarrier,

    // Pending flush handles
    handles: FlushHandles,
}

impl FlushingService {
    /// Creates a new `FlushingService` with the given flushers.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        logs_flusher: LogsFlusher,
        trace_flusher: Arc<TraceFlusher>,
        stats_flusher: Arc<StatsFlusher>,
        proxy_flusher: Arc<ProxyFlusher>,
        metrics_flushers: Arc<Vec<MetricsFlusher>>,
        metrics_aggr_handle: MetricsAggregatorHandle,
        dsm_processor: Option<Arc<crate::traces::data_streams::DsmProcessor>>,
        ingest_barrier: IngestBarrier,
    ) -> Self {
        Self {
            logs_flusher,
            trace_flusher,
            stats_flusher,
            proxy_flusher,
            metrics_flushers,
            dsm_processor,
            metrics_aggr_handle,
            ingest_barrier,
            handles: FlushHandles::new(),
        }
    }

    /// Returns `true` if any flush operation is still pending.
    #[must_use]
    pub fn has_pending_handles(&self) -> bool {
        self.handles.has_pending()
    }

    /// Spawns non-blocking flush tasks for all flushers.
    ///
    /// This method spawns async tasks for logs, traces, metrics, stats, and proxy flushers.
    /// The tasks run concurrently and their handles are stored for later awaiting.
    ///
    /// For metrics, this first fetches data from the aggregator, then spawns flush tasks
    /// for each metrics flusher (supporting multiple endpoints).
    pub async fn spawn_non_blocking(&mut self) {
        // Spawn logs flush
        let lf = self.logs_flusher.clone();
        self.handles
            .log_flush_handles
            .push(tokio::spawn(async move { lf.flush(None).await }));

        // Spawn traces flush
        let tf = self.trace_flusher.clone();
        self.handles
            .trace_flush_handles
            .push(tokio::spawn(async move {
                tf.flush(None).await.unwrap_or_default()
            }));

        // Spawn metrics flush
        // First get the data from aggregator, then spawn flush tasks for each flusher
        let flush_response = self
            .metrics_aggr_handle
            .clone()
            .flush()
            .await
            .expect("can't flush metrics handle");
        let series = flush_response.series;
        let sketches = flush_response.distributions;

        for (idx, flusher) in self.metrics_flushers.iter().enumerate() {
            let flusher = flusher.clone();
            let series_clone = series.clone();
            let sketches_clone = sketches.clone();
            let handle = tokio::spawn(async move {
                let (retry_series, retry_sketches) = flusher
                    .flush_metrics(series_clone, sketches_clone)
                    .await
                    .unwrap_or_default();
                MetricsRetryBatch {
                    flusher_id: idx,
                    series: retry_series,
                    sketches: retry_sketches,
                }
            });
            self.handles.metric_flush_handles.push(handle);
        }

        // Spawn stats flush
        let sf = Arc::clone(&self.stats_flusher);
        self.handles
            .stats_flush_handles
            .push(tokio::spawn(async move {
                sf.flush(false, None).await.unwrap_or_default()
            }));

        // Drain DSM pipeline stats into the proxy aggregator before flushing.
        if let Some(dsm) = &self.dsm_processor {
            dsm.drain_into_proxy().await;
        }

        // Spawn proxy flush
        let pf = self.proxy_flusher.clone();
        self.handles
            .proxy_flush_handles
            .push(tokio::spawn(async move {
                pf.flush(None).await.unwrap_or_default()
            }));
    }

    /// Awaits all pending flush handles and performs retry for failed flushes.
    ///
    /// This method:
    /// 1. Drains all pending handles
    /// 2. Awaits each handle's completion
    /// 3. For failed flushes that returned retry data, spawns redrive tasks
    /// 4. Waits for all redrive tasks to complete
    ///
    /// # Returns
    ///
    /// Returns `true` if any flush operation encountered an error.
    #[allow(clippy::too_many_lines)]
    pub async fn await_handles(&mut self) -> bool {
        let mut joinset = tokio::task::JoinSet::new();
        let mut flush_error = false;

        // Await stats handles with retry
        for handle in self.handles.stats_flush_handles.drain(..) {
            match handle.await {
                Ok(retry) => {
                    let sf = self.stats_flusher.clone();
                    if !retry.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} stats payloads",
                            retry.len()
                        );
                        joinset.spawn(async move {
                            sf.flush(false, Some(retry)).await;
                        });
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | stats flush error {e:?}");
                    flush_error = true;
                }
            }
        }

        // Await trace handles with retry
        for handle in self.handles.trace_flush_handles.drain(..) {
            match handle.await {
                Ok(retry) => {
                    let tf = self.trace_flusher.clone();
                    if !retry.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} trace payloads",
                            retry.len()
                        );
                        joinset.spawn(async move {
                            tf.flush(Some(retry)).await;
                        });
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | redrive trace error {e:?}");
                }
            }
        }

        // Await log handles with retry
        for handle in self.handles.log_flush_handles.drain(..) {
            match handle.await {
                Ok(retry) => {
                    if !retry.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} log payloads",
                            retry.len()
                        );
                    }
                    for item in retry {
                        let lf = self.logs_flusher.clone();
                        joinset.spawn(async move {
                            lf.flush(Some(item)).await;
                        });
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | redrive log error {e:?}");
                }
            }
        }

        // Await metrics handles with retry
        for handle in self.handles.metric_flush_handles.drain(..) {
            let mf = self.metrics_flushers.clone();
            match handle.await {
                Ok(retry_batch) => {
                    if !retry_batch.series.is_empty() || !retry_batch.sketches.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} series and {:?} sketch payloads",
                            retry_batch.series.len(),
                            retry_batch.sketches.len()
                        );
                        joinset.spawn(async move {
                            if let Some(flusher) = mf.get(retry_batch.flusher_id) {
                                flusher
                                    .flush_metrics(retry_batch.series, retry_batch.sketches)
                                    .await;
                            }
                        });
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | redrive metrics error {e:?}");
                }
            }
        }

        // Await proxy handles with retry
        for handle in self.handles.proxy_flush_handles.drain(..) {
            match handle.await {
                Ok(batch) => {
                    if !batch.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | Redriving {:?} APM proxy payloads",
                            batch.len()
                        );
                    }

                    let pf = self.proxy_flusher.clone();
                    joinset.spawn(async move {
                        pf.flush(Some(batch)).await;
                    });
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | Redrive error in APM proxy: {e:?}");
                }
            }
        }

        // Wait for all redrive operations to complete
        while let Some(result) = joinset.join_next().await {
            if let Err(e) = result {
                error!("FLUSHING_SERVICE | redrive request error {e:?}");
                flush_error = true;
            }
        }

        flush_error
    }

    /// Performs a blocking flush of all telemetry data.
    ///
    /// Flushes logs, metrics (series and distributions), traces, stats, and APM proxy
    /// data in parallel using `tokio::join!`. Unlike `spawn_non_blocking`, this waits
    /// for all flushes to complete before returning.
    ///
    /// The stats flusher respects its normal timing constraints (time-based bucketing),
    /// which may result in some stats being held back until the next flush cycle.
    ///
    /// Returns `true` when at least one flusher finished with payloads it could
    /// not deliver. See [`flush_blocking_inner`](Self::flush_blocking_inner).
    pub async fn flush_blocking(&self) -> bool {
        self.flush_blocking_inner(false).await
    }

    /// Performs a final blocking flush of all telemetry data before shutdown.
    ///
    /// Flushes logs, metrics (series and distributions), traces, stats, and APM proxy
    /// data in parallel. Unlike `flush_blocking`, this forces the stats flusher to
    /// flush immediately regardless of its normal timing constraints.
    ///
    /// Use this during shutdown when this is the last opportunity to send data.
    ///
    /// Returns `true` when at least one flusher finished with payloads it could
    /// not deliver. See [`flush_blocking_inner`](Self::flush_blocking_inner).
    pub async fn flush_blocking_final(&self) -> bool {
        self.flush_blocking_inner(true).await
    }

    /// Internal implementation for blocking flush operations.
    ///
    /// Fetches metrics from the aggregator and flushes all data types in parallel.
    ///
    /// Returns `true` when at least one flusher handed back payloads it could
    /// not deliver after exhausting its own retries. Unlike the
    /// [`spawn_non_blocking`](Self::spawn_non_blocking) path, this one does not
    /// redrive them, so the return value is the only signal that data was
    /// drained without reaching the intake.
    async fn flush_blocking_inner(&self, force_stats: bool) -> bool {
        // Without this, the flush can miss the `aws.lambda` span sent just before it.
        match tokio::time::timeout(INGEST_BARRIER_TIMEOUT, self.ingest_barrier.wait()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!("FLUSHING_SERVICE | {e}"),
            Err(_) => debug!("FLUSHING_SERVICE | Timed out waiting for queued traces and stats"),
        }

        // A failed handle means the aggregator task is gone and its buffered
        // metrics are lost, so report them as undelivered and continue with an
        // empty response rather than panicking: the release profile uses
        // panic = "abort", so a panic here would take down the process.
        let (flush_response, metrics_handle_failed) = match self.metrics_aggr_handle.flush().await {
            Ok(response) => (response, false),
            Err(e) => {
                error!("FLUSHING_SERVICE | Metrics aggregator handle failed to flush: {e}");
                (
                    FlushResponse {
                        series: Vec::new(),
                        distributions: Vec::new(),
                    },
                    true,
                )
            }
        };

        let metrics_futures: Vec<_> = self
            .metrics_flushers
            .iter()
            .map(|f| {
                f.flush_metrics(
                    flush_response.series.clone(),
                    flush_response.distributions.clone(),
                )
            })
            .collect();

        // Drain DSM pipeline stats into the proxy aggregator before flushing.
        if let Some(dsm) = &self.dsm_processor {
            dsm.drain_into_proxy().await;
        }

        let (logs, metrics, traces, stats, proxy) = tokio::join!(
            self.logs_flusher.flush(None),
            futures::future::join_all(metrics_futures),
            self.trace_flusher.flush(None),
            self.stats_flusher.flush(force_stats, None),
            self.proxy_flusher.flush(None),
        );

        let undelivered = [
            ("logs", !logs.is_empty()),
            (
                "metrics",
                metrics_handle_failed
                    || metrics.iter().any(|retry| {
                        retry.as_ref().is_some_and(|(series, sketches)| {
                            !series.is_empty() || !sketches.is_empty()
                        })
                    }),
            ),
            ("traces", traces.is_some_and(|t| !t.is_empty())),
            ("stats", stats.is_some_and(|s| !s.is_empty())),
            ("proxy", proxy.is_some_and(|p| !p.is_empty())),
        ];

        let failed: Vec<&str> = undelivered
            .iter()
            .filter_map(|(name, failed)| failed.then_some(*name))
            .collect();

        if !failed.is_empty() {
            error!(
                "FLUSHING_SERVICE | Dropping undelivered payloads after blocking flush: {}",
                failed.join(", ")
            );
        }

        !failed.is_empty()
    }
}

impl std::fmt::Debug for FlushingService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlushingService")
            .field("handles", &self.handles)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;

    use dogstatsd::{
        aggregator::AggregatorService as MetricsAggregatorService, api_key::ApiKeyFactory,
        metric::EMPTY_TAGS,
    };
    use libdd_common::Endpoint;
    use libdd_trace_utils::{
        send_data::SendDataBuilder, trace_utils::TracerHeaderTags,
        tracer_payload::TracerPayloadCollection,
    };
    use tokio::sync::Mutex;

    use super::*;
    use crate::{
        LAMBDA_RUNTIME_SLUG,
        config::Config,
        lifecycle::invocation::processor_service::InvocationProcessorHandle,
        logs::aggregator_service::AggregatorService as LogsAggregatorService,
        startup::build_trace_agent,
        tags::provider::Provider,
        traces::{proxy_aggregator, trace_aggregator::SendDataBuilderInfo},
    };

    /// A payload sent just before a blocking flush is part of that flush. On this
    /// single-threaded runtime the forwarder task cannot run until the flush yields, and the
    /// stopped metrics aggregator keeps the flush from yielding before it reads the traces.
    #[tokio::test]
    async fn blocking_flush_includes_traces_still_queued_for_the_aggregator() {
        let config = Arc::new(Config::default());
        let api_key_factory = Arc::new(ApiKeyFactory::new("test-key"));
        let client = crate::http::get_client(&config);
        let tags_provider = Arc::new(Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let (_trace_agent, pipeline) = build_trace_agent(
            &config,
            &api_key_factory,
            &tags_provider,
            InvocationProcessorHandle::noop(),
            None,
            &client,
            Arc::new(Mutex::new(proxy_aggregator::Aggregator::default())),
            None,
        );
        let (logs_service, logs_handle) = LogsAggregatorService::default();
        tokio::spawn(logs_service.run());
        let (_, metrics_handle) = MetricsAggregatorService::new(EMPTY_TAGS, 1).unwrap();
        let service = FlushingService::new(
            LogsFlusher::new(api_key_factory, logs_handle, config, client),
            pipeline.trace_flusher,
            pipeline.stats_flusher,
            pipeline.proxy_flusher,
            Arc::new(Vec::new()),
            metrics_handle,
            None,
            pipeline.ingest_barrier,
        );

        let tags = TracerHeaderTags::default();
        let payload = SendDataBuilder::new(
            1,
            TracerPayloadCollection::V07(Vec::new()),
            tags.clone(),
            &Endpoint::from_slice("http://127.0.0.1:1"),
        );
        pipeline
            .trace_tx
            .send(SendDataBuilderInfo::new(payload, 1, tags.into()))
            .await
            .unwrap();
        service.flush_blocking().await;

        let left_behind = pipeline
            .trace_aggregator_handle
            .get_batches()
            .await
            .unwrap();
        assert!(left_behind.is_empty(), "the flush missed the queued trace");
    }
}
